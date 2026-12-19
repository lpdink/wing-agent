//! `wing start` — spawn gateway daemon.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use super::backend_config::core_logs_dir;
use super::discover::find_gateway_executable;

/// Result of the launch and readiness probe.
#[derive(Debug)]
pub enum StartOutcome {
    AlreadyRunning,
    SpawnedUnconfirmed { pid: u32, log_path: PathBuf },
    Ready,
}

/// Start the gateway daemon while preserving the standalone start contract.
pub async fn start_gateway(host: &str, port: u16) -> anyhow::Result<()> {
    start_gateway_outcome_with_mode(host, port, false)
        .await
        .map(|_| ())
}

/// Start the gateway and let restart enforce strict readiness.
pub async fn start_gateway_outcome(host: &str, port: u16) -> anyhow::Result<StartOutcome> {
    start_gateway_outcome_with_mode(host, port, true).await
}

async fn start_gateway_outcome_with_mode(
    host: &str,
    port: u16,
    strict_ready: bool,
) -> anyhow::Result<StartOutcome> {
    let http_base = format!("http://{}", super::common::format_host_port(host, port));
    let gateway_host = super::common::unbracket_host(host);

    if let Ok(client) = wing_api_client::GatewayClient::new(&http_base, None)
        && let Ok(health) = client.health().await
        && health.service == "wing-gateway"
    {
        let _ = writeln!(
            io::stderr(),
            "Gateway already running ({}, v{}, commit {})",
            super::common::gateway_ws_url(host, port),
            health.version,
            health.commit.as_deref().unwrap_or("unknown"),
        );
        return Ok(StartOutcome::AlreadyRunning);
    }

    let port_in_use = matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::TcpStream::connect(super::common::format_host_port(host, port)),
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

    let gateway_bin = find_gateway_executable()?;
    let log_dir = core_logs_dir();
    std::fs::create_dir_all(&log_dir)?;
    let log_path = log_dir.join("gateway.log");
    let log_out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let log_err = log_out.try_clone()?;

    #[cfg(unix)]
    let mut child = {
        let mut cmd = std::process::Command::new(&gateway_bin);
        cmd.args(["-H", gateway_host, "-p", &port.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_out))
            .stderr(Stdio::from(log_err));
        spawn_detached(&mut cmd).map_err(|e| anyhow::anyhow!("Failed to spawn gateway: {e}"))?
    };

    #[cfg(not(unix))]
    let mut child = std::process::Command::new(&gateway_bin)
        .args(["-H", gateway_host, "-p", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err))
        .spawn()
        .map_err(|e| anyhow::anyhow!("Failed to spawn gateway: {e}"))?;

    let pid = child.id();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let client = wing_api_client::GatewayClient::new(&http_base, None)
        .map_err(|e| anyhow::anyhow!("Failed to create HTTP client: {e}"))?;

    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        let healthy = tokio::time::timeout(remaining, client.health()).await;
        if let Ok(Ok(health)) = healthy
            && health.service == "wing-gateway"
        {
            if strict_ready && let Ok(Some(status)) = child.try_wait() {
                let last_lines = recent_log_lines(&log_path);
                anyhow::bail!("Gateway exited immediately ({status}):\n{last_lines}");
            }
            let _ = writeln!(
                io::stderr(),
                "Gateway started (PID {pid}, {})",
                super::common::gateway_ws_url(host, port)
            );
            let _ = writeln!(io::stderr(), "Log: {}", log_path.display());
            return Ok(StartOutcome::Ready);
        }

        if let Ok(Some(status)) = child.try_wait() {
            let last_lines = recent_log_lines(&log_path);
            anyhow::bail!("Gateway exited immediately ({status}):\n{last_lines}");
        }

        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100).min(remaining)).await;
    }

    let _ = writeln!(
        io::stderr(),
        "⚠ Gateway process spawned (PID {pid}) but not yet reachable after 5s. \
         Check logs: {}",
        log_path.display()
    );
    let _ = writeln!(io::stderr(), "Log: {}", log_path.display());
    Ok(StartOutcome::SpawnedUnconfirmed { pid, log_path })
}

fn recent_log_lines(log_path: &std::path::Path) -> String {
    std::fs::read_to_string(log_path)
        .unwrap_or_default()
        .lines()
        .rev()
        .take(5)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Spawn the gateway in its own session, without a controlling terminal.
#[cfg(unix)]
fn spawn_detached(cmd: &mut std::process::Command) -> io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    // SAFETY: the child setup only calls async-signal-safe functions.
    unsafe { cmd.pre_exec(detach_from_terminal) };
    cmd.spawn()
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
