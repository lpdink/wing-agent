//! `wing start` — spawn gateway daemon.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::process::Stdio;
use std::time::Duration;

use super::backend_config::core_logs_dir;
use super::discover::find_gateway_executable;

/// Start the gateway daemon.
///
/// First checks if a gateway is already running via HTTP health check.
/// If not, spawns a new gateway process and polls health until ready.
///
/// "Already running" only counts for **this** `WING_HOME`'s gateway: one that
/// belongs to another home is refused (`bail!` → non-zero exit) rather than
/// reported as running, which is what left a fresh `WING_HOME` without a
/// gateway of its own.
pub async fn start_gateway(host: &str, port: u16) -> anyhow::Result<()> {
    let http_base = format!("http://{host}:{port}");

    // Check if gateway is already running via health check.
    if let Ok(client) = wing_api_client::GatewayClient::new(&http_base, None)
        && let Ok(health) = client.health().await
        && health.service == "wing-gateway"
    {
        super::gateway_identity::ensure_own(&health, host, port)?;
        // 走 stderr：headless 前端（`wing acp` / `wing -p`）的 stdout 只承载协议帧
        // （ACP 的 JSON-RPC / NDJSON），拉起过程的消息插进去就是首行 parse error。
        let _ = writeln!(
            io::stderr(),
            "Gateway already running (ws://{host}:{port}/ws, v{}, commit {})",
            health.version,
            health.commit.as_deref().unwrap_or("unknown"),
        );
        return Ok(());
    }

    // Port might be in use by a non-gateway service.
    // Use a short timeout: on WSL2/container environments, SYN to a closed
    // port may be silently dropped (no RST), causing connect to block for
    // the kernel's full TCP retry window (~63s).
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

    #[cfg(unix)]
    let mut child = {
        let mut cmd = std::process::Command::new(&gateway_bin);
        cmd.args(["-H", host, "-p", &port.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_out))
            .stderr(Stdio::from(log_err));
        spawn_detached(&mut cmd).map_err(|e| anyhow::anyhow!("Failed to spawn gateway: {e}"))?
    };

    #[cfg(not(unix))]
    let mut child = std::process::Command::new(&gateway_bin)
        .args(["-H", host, "-p", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err))
        .spawn()
        .map_err(|e| anyhow::anyhow!("Failed to spawn gateway: {e}"))?;

    // Child is intentionally not awaited — it keeps running in the background.
    // `Child::drop` does not kill the process.
    let pid = child.id();

    // Poll health endpoint until gateway is ready (up to 5 seconds).
    let poll_interval = Duration::from_millis(100);
    let timeout = Duration::from_secs(5);
    let deadline = std::time::Instant::now() + timeout;

    let client = wing_api_client::GatewayClient::new(&http_base, None)
        .map_err(|e| anyhow::anyhow!("Failed to create HTTP client: {e}"))?;

    let mut ready = false;
    loop {
        if std::time::Instant::now() >= deadline {
            break;
        }

        // Our own child first: if it is already gone, the health answer below
        // would be someone else's gateway and "ready" would be a lie (the log
        // tail is the useful part, and it is only one `bail!` away).
        if let Ok(Some(status)) = child.try_wait() {
            let log_content = std::fs::read_to_string(&log_path).unwrap_or_default();
            let last_lines: String = log_content
                .lines()
                .rev()
                .take(5)
                .collect::<Vec<_>>()
                .join("\n");
            anyhow::bail!("Gateway exited immediately ({status}):\n{last_lines}");
        }

        // Ready means *our* home's gateway answering: a foreign one that won the
        // port race answers here too, and claiming it would hand the caller
        // someone else's gateway (the same trap, on the spawn path).
        if let Ok(health) = client.health().await
            && health.service == "wing-gateway"
            && !matches!(
                super::gateway_identity::identity(&health, host, port),
                super::gateway_identity::Identity::Foreign(_)
            )
        {
            ready = true;
            break;
        }

        tokio::time::sleep(poll_interval).await;
    }

    // The caller’s PTY may hang up while restart polls health.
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
