//! `wing start` — spawn gateway daemon.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::process::Stdio;
use std::time::Duration;

use tokio::time::{Instant, sleep_until, timeout_at};
use wing_api_client::{GatewayClient, models::HealthResponse};

use super::backend_config::core_logs_dir;
use super::discover::find_gateway_executable;

const START_TIMEOUT: Duration = Duration::from_secs(5);
const LOCK_RETRY_MS: [u64; 6] = [100, 200, 400, 800, 1000, 1000];

async fn healthy(client: &GatewayClient, deadline: Instant) -> Option<HealthResponse> {
    if Instant::now() >= deadline {
        return None;
    }
    let health = timeout_at(deadline, client.health()).await.ok()?.ok()?;
    (health.service == "wing-gateway").then_some(health)
}

fn report_running(host: &str, port: u16, health: HealthResponse) {
    // Headless clients reserve stdout for protocol frames.
    let _ = writeln!(
        io::stderr(),
        "Gateway already running (ws://{host}:{port}/ws, {}, commit {})",
        health.version,
        health.commit.as_deref().unwrap_or("unknown"),
    );
}

/// Reuse a healthy endpoint or spawn a detached gateway and poll for readiness.
pub async fn start_gateway(host: &str, port: u16) -> anyhow::Result<()> {
    start(host, port, false).await
}

/// A command needs a usable gateway and should silently reuse a healthy one.
pub(super) async fn auto_start_gateway(host: &str, port: u16) -> anyhow::Result<()> {
    start(host, port, true).await
}

async fn start(host: &str, port: u16, automatic: bool) -> anyhow::Result<()> {
    let deadline = Instant::now() + START_TIMEOUT;
    let client = GatewayClient::new(format!("http://{host}:{port}"), None)
        .map_err(|e| anyhow::anyhow!("Failed to create HTTP client: {e}"))?;
    if let Some(health) = healthy(&client, deadline).await {
        if !automatic {
            report_running(host, port, health);
        }
        return Ok(());
    }
    if Instant::now() >= deadline {
        anyhow::bail!("Gateway health check at {host}:{port} timed out after 5s");
    }

    // Port might be in use by a non-gateway service. Use a short timeout: on WSL2/container environments,
    // SYN to a closed port may be silently dropped (no RST), causing connect to block for the kernel's
    // full TCP retry window (~63s).
    let port_in_use = matches!(
        timeout_at(
            deadline.min(Instant::now() + Duration::from_secs(2)),
            tokio::net::TcpStream::connect(format!("{host}:{port}")),
        )
        .await,
        Ok(Ok(_))
    );
    if port_in_use {
        anyhow::bail!(
            "Port {port} is already in use by another process (not wing-gateway). \
             Use --port to specify a different port."
        );
    }

    // Find gateway executable.
    let gateway_bin = find_gateway_executable()?;

    // Prepare the daemon log file — append mode, under the backend's log
    // directory. Crash output from previous gateway runs must survive a
    // restart (`wing start` may be called while old logs are still needed).
    let log_dir = core_logs_dir();
    std::fs::create_dir_all(&log_dir)?;
    let log_path = log_dir.join("gateway.log");
    let log_out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let log_err = log_out.try_clone()?;

    let mut cmd = std::process::Command::new(&gateway_bin);
    // The daemon and its tools can outlive the T3 thread that launched Wing.
    for (name, _) in std::env::vars_os() {
        let key = name.as_encoded_bytes();
        if key.starts_with(b"T3_ACP_MCP_") || key == b"T3CODE_THREAD_ID" {
            cmd.env_remove(name);
        }
    }
    cmd.args(["-H", host, "-p", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(log_out)
        .stderr(log_err);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: the child setup only calls async-signal-safe functions.
        unsafe { cmd.pre_exec(detach_from_terminal) };
    }
    let mut spawn = || {
        if Instant::now() >= deadline {
            anyhow::bail!("Gateway startup at {host}:{port} timed out after 5s");
        }
        cmd.spawn()
            .map_err(|e| anyhow::anyhow!("Failed to spawn gateway {}: {e}", gateway_bin.display()))
    };
    let mut child = spawn()?;
    let poll_interval = Duration::from_millis(100);
    let mut retries = LOCK_RETRY_MS.into_iter().map(Duration::from_millis);

    let ready = loop {
        let health = healthy(&client, deadline).await;
        let Some(status) = child.try_wait()? else {
            if health.is_some() || Instant::now() >= deadline {
                break health.is_some();
            }
            sleep_until(deadline.min(Instant::now() + poll_interval)).await;
            continue;
        };

        // The gateway returns EX_TEMPFAIL while the previous writer drains.
        // A concurrent starter can win the endpoint during the handoff.
        if status.code() == Some(75) {
            let mut running = health;
            if running.is_none()
                && let Some(delay) = retries.next()
                && Instant::now() + delay < deadline
            {
                sleep_until(deadline.min(Instant::now() + delay)).await;
                running = healthy(&client, deadline).await;
                if running.is_none() && Instant::now() < deadline {
                    child = spawn()?;
                    continue;
                }
            }
            if let Some(health) = running {
                report_running(host, port, health);
                return Ok(());
            }
        }
        let log_content = std::fs::read_to_string(&log_path).unwrap_or_default();
        let last_lines: String = log_content
            .lines()
            .rev()
            .take(5)
            .collect::<Vec<_>>()
            .join("\n");
        anyhow::bail!("Gateway exited immediately ({status}):\n{last_lines}");
    };

    // The caller’s PTY may hang up while restart polls health.
    let pid = child.id();
    if ready {
        let _ = writeln!(
            io::stderr(),
            "Gateway started (PID {pid}, ws://{host}:{port}/ws)"
        );
    } else {
        let message = format!(
            "Gateway process spawned (PID {pid}) but not yet reachable after 5s. \
             Check logs: {}",
            log_path.display()
        );
        if automatic {
            anyhow::bail!(message);
        }
        let _ = writeln!(io::stderr(), "⚠ {message}");
    }
    let _ = writeln!(io::stderr(), "Log: {}", log_path.display());
    Ok(())
}

#[cfg(unix)]
fn detach_from_terminal() -> io::Result<()> {
    // SAFETY: setsid and signal take scalar arguments and do not dereference pointers.
    unsafe {
        if libc::setsid() == -1 {
            return Err(io::Error::last_os_error());
        }
        // SIG_IGN crosses exec, so undo the restart command's dispositions.
        libc::signal(libc::SIGHUP, libc::SIG_DFL);
        libc::signal(libc::SIGTERM, libc::SIG_DFL);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn detached_child_leads_its_own_session_and_restores_signals() {
        const CHILD: &str = "WING_TEST_DETACH_FROM_TERMINAL";
        if std::env::var_os(CHILD).is_some() {
            crate::cmd::common::ignore_terminal_hangup();
            super::detach_from_terminal().unwrap();
            unsafe {
                assert_eq!(libc::getsid(0), libc::getpid());
                for signal in [libc::SIGHUP, libc::SIGTERM] {
                    assert_eq!(libc::signal(signal, libc::SIG_DFL), libc::SIG_DFL);
                }
            }
            assert_eq!(
                super::detach_from_terminal().unwrap_err().raw_os_error(),
                Some(libc::EPERM),
            );
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cmd::start::tests::detached_child_leads_its_own_session_and_restores_signals",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "isolated process setup failed: {status}");
    }
}
