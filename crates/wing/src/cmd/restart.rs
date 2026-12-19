//! `wing restart` — stop + start, as one command.
//!
//! The scripted `wing stop && wing start` pair, with the two idempotent cases
//! handled the same way they are on their own: a gateway that is not running
//! is simply started, and one that is running is shut down first (confirming
//! its response peer stops accepting connections) before replacement probing.
//!
//! **A stop that does not finish is a failed restart, not a warning.** When
//! listener closure is not confirmed after the stop window, starting anyway
//! is worse than useless: `wing start` probes the endpoint, sees the dying
//! process answering, concludes "already running" and skips the spawn — and
//! once that process finishes exiting a few seconds later there is no gateway
//! at all, while the command has already reported success. So that case stops
//! here: nothing is started, the receipt says `ok: false` with
//! `stop: "shutdown_initiated"`, and the exit code is non-zero. A retry once
//! the old process is gone (or a `wing start`) is a plain second command.
//!
//! `--json` reports the endpoint and the stop outcome; the spawn messages
//! from `wing start` go to stderr, so stdout stays machine-readable.

use std::io::Write;
use std::process::ExitCode;

use serde::Serialize;

use super::backend_config::read_backend_gateway_config;
use super::{common, start, stop};

/// Output of `wing restart` (also used with `--json`).
#[derive(Serialize)]
struct RestartOutput {
    /// True only when a reachable gateway is serving the endpoint at return
    /// time. `false` means the restart did **not** happen (the old process
    /// would not go away), not merely that it went slowly.
    ok: bool,
    host: String,
    port: u16,
    /// What the stop half found — `"stopped"` / `"not_running"` /
    /// `"shutdown_initiated"` (`false`-`ok` case: the old process was still
    /// reachable after the stop window, so nothing was started).
    stop: &'static str,
}

impl RestartOutput {
    fn print_json(&self) {
        let json = serde_json::to_string(self).expect("restart receipt has only scalar fields");
        common::println_or_ignore(format_args!("{json}"));
    }
}

/// Entry point for `wing restart`.
pub async fn run(host: Option<String>, port: Option<u16>, json: bool) -> ExitCode {
    common::ignore_terminal_hangup();

    let gw = read_backend_gateway_config();
    let host = host.unwrap_or(gw.host);
    let port = port.unwrap_or(gw.port);

    let stop_outcome = match stop::stop_gateway_quiet(&host, port).await {
        Ok(outcome) => outcome,
        Err(e) => return common::fail("restart", e),
    };
    let stop_label = match stop_outcome {
        stop::StopOutcome::Stopped => "stopped",
        stop::StopOutcome::NotRunning => "not_running",
        stop::StopOutcome::ShutdownInitiated => return report_unreplaced(host, port, json),
    };

    let start_outcome = match start::start_gateway_outcome(&host, port).await {
        Ok(outcome) => outcome,
        Err(e) => return report_start_failure(host, port, json, stop_label, e.to_string()),
    };
    match start_outcome {
        start::StartOutcome::Ready => {}
        start::StartOutcome::AlreadyRunning => {
            return report_start_failure(
                host,
                port,
                json,
                stop_label,
                "gateway was already running and was not replaced".to_string(),
            );
        }
        start::StartOutcome::SpawnedUnconfirmed { pid, log_path } => {
            return report_start_failure(
                host,
                port,
                json,
                stop_label,
                format!(
                    "gateway process {pid} was spawned but did not become ready within 5s; \
                     check logs at {}",
                    log_path.display()
                ),
            );
        }
    }

    let output = RestartOutput {
        ok: true,
        host,
        port,
        stop: stop_label,
    };
    if json {
        output.print_json();
    } else {
        common::println_or_ignore(format_args!(
            "restart: gateway ready at {} (stop: {})",
            common::gateway_ws_url(&output.host, output.port),
            output.stop
        ));
    }
    ExitCode::SUCCESS
}

/// The stop half left the old process running: report it and start nothing.
fn report_unreplaced(host: String, port: u16, json: bool) -> ExitCode {
    let output = RestartOutput {
        ok: false,
        host,
        port,
        stop: "shutdown_initiated",
    };
    if json {
        output.print_json();
    } else {
        common::println_or_ignore(format_args!(
            "restart: FAILED — the gateway at {} did not exit; \
             no new gateway was started",
            common::gateway_ws_url(&output.host, output.port)
        ));
    }
    let _ = writeln!(
        std::io::stderr(),
        "wing restart error: could not confirm the previous gateway listener at {} stopped \
         within 5s, so no new gateway was started; check `wing status` and retry once it is gone",
        common::gateway_ws_url(&output.host, output.port)
    );
    ExitCode::FAILURE
}

fn report_start_failure(
    host: String,
    port: u16,
    json: bool,
    stop: &'static str,
    detail: String,
) -> ExitCode {
    let output = RestartOutput {
        ok: false,
        host,
        port,
        stop,
    };
    if json {
        output.print_json();
    }
    let _ = writeln!(
        std::io::stderr(),
        "wing restart error: {detail}; no ready replacement was confirmed at {}; \
         check `wing status` and the gateway log",
        common::gateway_ws_url(&output.host, output.port)
    );
    ExitCode::FAILURE
}
