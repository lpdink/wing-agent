//! `wing start` — spawn gateway daemon.

use std::fs::OpenOptions;
use std::process::Stdio;
use std::time::Duration;

use super::backend_config::core_logs_dir;
use super::discover::find_gateway_executable;

/// Start the gateway daemon.
///
/// First checks if a gateway is already running via HTTP health check.
/// If not, spawns a new gateway process and polls health until ready.
pub async fn start_gateway(host: &str, port: u16) -> anyhow::Result<()> {
    let http_base = format!("http://{host}:{port}");

    // Check if gateway is already running via health check.
    if let Ok(client) = wing_api_client::GatewayClient::new(&http_base, None)
        && let Ok(health) = client.health().await
        && health.service == "wing-gateway"
    {
        // 走 stderr：headless 前端（`wing acp` / `wing -p`）的 stdout 只承载协议帧
        // （ACP 的 JSON-RPC / NDJSON），拉起过程的消息插进去就是首行 parse error。
        eprintln!(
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

    // Spawn the gateway as a real daemon: its own session, no controlling
    // terminal, stdio off the caller's terminal. `process_group(0)` is **not**
    // enough — it only starts a new process group, so the child stays in the
    // caller's session and is still reached by the PTY teardown that kills a
    // terminal-hosted gateway (and by anything else the terminal sends on
    // close). See `spawn_detached`.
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

        // Check if health endpoint is responding.
        if let Ok(health) = client.health().await
            && health.service == "wing-gateway"
        {
            ready = true;
            break;
        }

        // Check if the child process exited.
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

        tokio::time::sleep(poll_interval).await;
    }

    if ready {
        // 同「already running」：消息保留，但走 stderr（见上）。
        eprintln!("Gateway started (PID {pid}, ws://{host}:{port}/ws)");
    } else {
        eprintln!(
            "⚠ Gateway process spawned (PID {pid}) but not yet reachable after 5s. \
             Check logs: {}",
            log_path.display()
        );
    }
    eprintln!("Log: {}", log_path.display());
    Ok(())
}

/// Spawn `cmd` as a session leader with no controlling terminal — a daemon.
///
/// `Command::process_group(0)` only starts a new **process group**; the child
/// stays in the caller's session and keeps the caller's controlling terminal.
/// That is exactly how a gateway started from a terminal (Ghostty, a web
/// terminal hosted by another gateway, an ssh session) ends up being torn down
/// together with it. `setsid()` is the primitive that actually detaches: new
/// session, no controlling terminal, so a hangup of the caller's PTY cannot
/// reach it.
///
/// The dispositions of `SIGHUP`/`SIGTERM` are reset to default here because
/// `Ignore` is inherited across `exec`: `wing restart` ignores both while it
/// watches its own gateway die, and the replacement must not inherit that.
#[cfg(unix)]
fn spawn_detached(cmd: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    // SAFETY: the closure runs in the forked child before `exec` and only calls
    // async-signal-safe functions (`setsid`, `signal`).
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            Ok(())
        });
    }
    cmd.spawn()
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::{Duration, Instant};

    /// The daemon must lead its own session — that is the property the old
    /// `process_group(0)` only looked like it had.
    #[test]
    fn detached_child_leads_its_own_session() {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "sleep 5"]);
        let mut child = super::spawn_detached(&mut cmd).expect("spawn");

        let ours = unsafe { libc::getsid(0) };
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut theirs = 0;
        while Instant::now() < deadline {
            theirs = unsafe { libc::getsid(child.id() as libc::pid_t) };
            if theirs != 0 && theirs != ours {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let _ = child.kill();
        let _ = child.wait();
        assert!(ours > 0, "getsid(0) failed");
        assert_eq!(
            theirs,
            child.id() as libc::pid_t,
            "child must be its own session leader (ours={ours}, child={})",
            child.id()
        );
    }
}
