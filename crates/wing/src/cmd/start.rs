//! `wing start` — spawn gateway daemon.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::process::Stdio;
use std::time::Duration;

use tokio::time::{Instant, sleep, timeout_at};
use wing_api_client::{GatewayClient, models::HealthResponse};

use super::backend_config::core_logs_dir;
use super::discover::find_gateway_executable;

const START_TIMEOUT: Duration = Duration::from_secs(5);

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
        "Gateway already running (ws://{host}:{port}/ws, v{}, commit {})",
        health.version.strip_prefix('v').unwrap_or(&health.version),
        health.commit.as_deref().unwrap_or("unknown"),
    );
}

/// Reuse a healthy endpoint or spawn a detached gateway and poll for readiness.
pub async fn start_gateway(host: &str, port: u16) -> anyhow::Result<()> {
    let client = GatewayClient::new(format!("http://{host}:{port}"), None)
        .map_err(|e| anyhow::anyhow!("Failed to create HTTP client: {e}"))?;
    if let Some(health) = healthy(&client, Instant::now() + START_TIMEOUT).await {
        report_running(host, port, health);
        return Ok(());
    }

    // Port might be in use by a non-gateway service. Use a short timeout: on WSL2/container environments,
    // SYN to a closed port may be silently dropped (no RST), causing connect to block for the kernel's
    // full TCP retry window (~63s).
    let port_in_use = matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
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

    let mut cmd = std::process::Command::new(gateway_bin);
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
        cmd.spawn()
            .map_err(|e| anyhow::anyhow!("Failed to spawn gateway: {e}"))
    };
    let mut child = spawn()?;
    let poll_interval = Duration::from_millis(100);
    let retry_until = Instant::now() + START_TIMEOUT;
    let mut retry_delay = poll_interval;
    let mut deadline = retry_until;

    let ready = loop {
        let health = healthy(&client, deadline).await;
        let Some(status) = child.try_wait()? else {
            if health.is_some() || Instant::now() >= deadline {
                break health.is_some();
            }
            sleep(poll_interval).await;
            continue;
        };

        // Both gateways return EX_TEMPFAIL while the previous writer drains.
        // A concurrent starter can win the endpoint during the handoff.
        if status.code() == Some(75) {
            let mut running = health;
            if running.is_none() && Instant::now() + retry_delay < retry_until {
                sleep(retry_delay).await;
                running = healthy(&client, retry_until).await;
                if running.is_none() && Instant::now() < retry_until {
                    retry_delay = (retry_delay * 2).min(Duration::from_secs(1));
                    child = spawn()?;
                    deadline = Instant::now() + START_TIMEOUT;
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
        let _ = writeln!(
            io::stderr(),
            "⚠ Gateway process spawned (PID {pid}) but not yet reachable after 5s. \
             Check logs: {}",
            log_path.display()
        );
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
