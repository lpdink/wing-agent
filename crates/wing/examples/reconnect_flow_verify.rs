//! Reconnect-flow verification — TUI reconnect after a gateway restart.
//!
//! Drives the *fixed* flow (`app::transport::connect_transport` +
//! `Transport::recover_session`) exactly as the TUI reconnect loop does:
//!
//! 1. `connect_transport` — one WebSocket per gateway episode
//! 2. `recover_session` — resume if available, or report an unavailable session
//!    so the TUI can return to its composer draft.
//!
//! Checks:
//! - recovery of an unavailable session completes without creating a session
//! - repeated connect → recover → drop cycles leave the fd count flat
//!   (regression check for the old leak: every failed resume attempt used
//!   to abandon a live WebSocket and leak one fd)
//!
//! Usage (against a sandbox gateway — see the repro from the bug report):
//! ```text
//! # Pass either an existing session id or a known unavailable id.
//! cargo run -p wing --example reconnect_flow_verify -- <ws_url> <http_base> <session_id> [cycles]
//! ```
//!
//! Not part of `cargo test` (examples are only built/run explicitly).

use std::io::Write as _;

use wing::app::transport::GatewayEndpoint;
use wing::app::transport::Transport;
use wing::app::transport::connect_transport;

fn fd_count() -> usize {
    std::fs::read_dir("/dev/fd")
        .map(|d| d.filter_map(|e| e.ok()).count())
        .unwrap_or(0)
}

fn report(msg: impl AsRef<str>) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{}", msg.as_ref());
    let _ = out.flush();
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let ws_url = args
        .next()
        .unwrap_or_else(|| "ws://127.0.0.1:32599/ws".to_string());
    let http_base = args
        .next()
        .unwrap_or_else(|| "http://127.0.0.1:32599".to_string());
    let session_id = args.next().expect("session_id to recover");
    let cycles: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(10);

    let endpoint = GatewayEndpoint {
        ws_url,
        http_base,
        api_key: None,
    };

    let baseline = fd_count();
    report(format!("baseline client fds: {baseline}"));

    // Cycle: gateway episode (connect) → session recovery (404 → draft) →
    // episode ends (drop). Mirrors the TUI loop across gateway flaps.
    for i in 0..cycles {
        let transport: Transport = connect_transport(&endpoint).await?;
        let recovery = transport
            .recover_session(&session_id, true)
            .await
            .map_err(|e| anyhow::anyhow!("recovery of lost session failed: {e}"))?;
        // Hold the transport briefly, as the TUI would between flaps.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(transport);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        report(format!(
            "cycle {i}: {recovery:?} · client fds: {} (+{})",
            fd_count(),
            fd_count().saturating_sub(baseline)
        ));
    }

    report(format!(
        "final client fds: {} (baseline {baseline}) — flat means no leak",
        fd_count()
    ));
    Ok(())
}
