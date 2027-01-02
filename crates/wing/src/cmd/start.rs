//! `wing start` — spawn gateway daemon.

use std::borrow::Cow;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::time::{Instant, sleep_until, timeout_at};
use wing_api_client::{GatewayClient, models::HealthResponse};

use super::backend_config::core_logs_dir;
use super::discover::find_gateway_executable;

const START_TIMEOUT: Duration = Duration::from_secs(5);
const LOCK_RETRY_MS: [u64; 6] = [100, 200, 400, 800, 1000, 1000];
const LOG_TAIL_BYTES: u64 = 8 * 1024;
const LOG_TAIL_LINES: usize = 5;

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
    let (log_out, log_reader) = open_gateway_log(&log_path)?;

    let mut cmd = std::process::Command::new(gateway_bin);
    cmd.args(["-H", host, "-p", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(log_out.try_clone()?)
        .stderr(log_out.try_clone()?);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: the child setup only calls async-signal-safe functions.
        unsafe { cmd.pre_exec(detach_from_terminal) };
    }
    let mut spawn = || -> anyhow::Result<Option<_>> {
        let log_start = log_out.metadata().map(|metadata| metadata.len());
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let child = cmd
            .spawn()
            .map_err(|e| anyhow::anyhow!("Failed to spawn gateway: {e}"))?;
        Ok(Some((child, log_start)))
    };
    let (mut child, mut log_start) = spawn()?
        .ok_or_else(|| anyhow::anyhow!("Gateway startup at {host}:{port} timed out after 5s"))?;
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

        // Both gateways return EX_TEMPFAIL while the previous writer drains.
        // A concurrent starter can win the endpoint during the handoff.
        if status.code() == Some(75) {
            let mut running = health;
            if running.is_none()
                && let Some(delay) = retries.next()
                && Instant::now() + delay < deadline
            {
                sleep_until(deadline.min(Instant::now() + delay)).await;
                running = healthy(&client, deadline).await;
                if running.is_none()
                    && Instant::now() < deadline
                    && let Some(attempt) = spawn()?
                {
                    (child, log_start) = attempt;
                    continue;
                }
            }
            if let Some(health) = running {
                report_running(host, port, health);
                return Ok(());
            }
        }
        let excerpt = failure_log_excerpt(log_reader, log_start);
        anyhow::bail!(
            "Gateway exited immediately ({status}):\n\
             Log appended since the last startup attempt ({}):\n{excerpt}",
            log_path.display(),
        );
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
fn open_gateway_log(path: &Path) -> io::Result<(File, io::Result<File>)> {
    let writer = OpenOptions::new().create(true).append(true).open(path)?;
    let reader = open_log_reader(path, &writer);
    Ok((writer, reader))
}

#[cfg(not(unix))]
use open_log_with_cloned_reader as open_gateway_log;

#[cfg(any(not(unix), test))]
fn open_log_with_cloned_reader(path: &Path) -> io::Result<(File, io::Result<File>)> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    match options.clone().read(true).open(path) {
        Ok(writer) => {
            // The clone stays on the writer's file and seeks only after the final child exits.
            let reader = writer.try_clone().and_then(|reader| {
                regular_log_metadata(&reader)?;
                Ok(reader)
            });
            Ok((writer, reader))
        }
        Err(read_error) => {
            // A log may be writable even when diagnostics cannot read it.
            let writer = options.open(path)?;
            Ok((writer, Err(read_error)))
        }
    }
}

#[cfg(unix)]
fn open_log_reader(path: &Path, writer: &File) -> io::Result<File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    // A replacement FIFO must not block a startup that already opened the writer.
    let reader = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let metadata = regular_log_metadata(&reader)?;
    let writer = writer.metadata()?;
    if (metadata.dev(), metadata.ino()) != (writer.dev(), writer.ino()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "log file changed while opening",
        ));
    }
    Ok(reader)
}

fn regular_log_metadata(file: &File) -> io::Result<Metadata> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    Ok(metadata)
}

fn failure_log_excerpt(reader: io::Result<File>, begin: io::Result<u64>) -> String {
    reader
        .and_then(|mut reader| {
            let begin = begin?;
            let end = reader.metadata()?.len();
            read_log_excerpt(&mut reader, begin, end)
        })
        .unwrap_or_else(|error| format!("Log excerpt unavailable: {error}"))
}

fn read_log_excerpt(reader: &mut (impl Read + Seek), begin: u64, end: u64) -> io::Result<String> {
    if end < begin {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "log file shrank during startup",
        ));
    }
    if end == begin {
        return Ok("No new log output.".into());
    }
    let start = begin.max(end.saturating_sub(LOG_TAIL_BYTES));
    let mut bytes = vec![0; (end - start) as usize];
    reader.seek(SeekFrom::Start(start))?;
    reader.read_exact(&mut bytes)?;

    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines().rev();
    let mut last_lines: Vec<_> = lines.by_ref().take(LOG_TAIL_LINES).collect();
    last_lines.reverse();
    let mut excerpt = String::new();
    if start > begin || lines.next().is_some() {
        excerpt.push_str("[Log excerpt truncated to the last 8 KiB and five lines]\n");
    }
    if matches!(text, Cow::Owned(_)) {
        excerpt.push_str("[Invalid UTF-8 replaced]\n");
    }
    let tail = last_lines
        .into_iter()
        .map(super::common::single_line)
        .collect::<Vec<_>>()
        .join("\n");
    if tail.trim().is_empty() {
        excerpt.push_str("No displayable text in the log excerpt.");
    } else {
        excerpt.push_str(&tail);
    }
    Ok(excerpt)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct ObservedLog {
        file: Cursor<Vec<u8>>,
        first_read: Option<u64>,
        bytes_read: usize,
    }

    impl Read for ObservedLog {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.first_read.get_or_insert(self.file.position());
            let read = self.file.read(bytes)?;
            self.bytes_read += read;
            Ok(read)
        }
    }

    impl Seek for ObservedLog {
        fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
            self.file.seek(from)
        }
    }

    #[test]
    fn reads_only_the_bounded_window_and_stops_at_the_end_snapshot() {
        let limit = LOG_TAIL_BYTES as usize;
        for (history, added) in [
            (0, 15),
            (8 * 1024 * 1024, 15),
            (32 * 1024 * 1024, 15),
            (22, 0),
            (22, limit - 1),
            (22, limit),
            (22, limit + 1),
            (22, 128 * 1024),
        ] {
            let mut bytes = vec![b'H'; history];
            bytes.extend(std::iter::repeat_n(b'N', added));
            let end = bytes.len() as u64;
            bytes.extend(b"AFTER_SNAPSHOT");
            let mut reader = ObservedLog {
                file: Cursor::new(bytes),
                first_read: None,
                bytes_read: 0,
            };
            let excerpt = read_log_excerpt(&mut reader, history as u64, end).unwrap();
            let expected_read = added.min(limit);
            assert_eq!(reader.bytes_read, expected_read);
            assert_eq!(
                reader.first_read,
                (added != 0).then_some(end - expected_read as u64)
            );
            assert!(!excerpt.contains("AFTER_SNAPSHOT"));
            if added != 0 {
                assert_eq!(excerpt.lines().last().unwrap(), "N".repeat(expected_read));
            } else {
                assert_eq!(excerpt, "No new log output.");
            }
        }
    }

    #[test]
    fn handles_crlf_partial_utf8_and_no_displayable_text() {
        let data = "中"
            .as_bytes()
            .iter()
            .copied()
            .chain(std::iter::repeat_n(b'a', LOG_TAIL_BYTES as usize - 8))
            .chain(b"\r\nLAST".iter().copied())
            .collect::<Vec<_>>();
        let end = data.len() as u64;
        assert_eq!(end, LOG_TAIL_BYTES + 1);
        let excerpt = read_log_excerpt(&mut Cursor::new(data), 0, end).unwrap();
        assert_eq!(excerpt.lines().nth(1), Some("[Invalid UTF-8 replaced]"));
        assert!(excerpt.lines().nth(2).unwrap().starts_with('\u{fffd}'));
        assert!(excerpt.ends_with("\nLAST"));
        assert!(!excerpt.contains('\r'));
        assert_eq!(
            read_log_excerpt(&mut Cursor::new(b" \x00\t\r\n"), 0, 5).unwrap(),
            "No displayable text in the log excerpt.",
        );
    }

    #[test]
    fn distinguishes_a_short_read_from_read_and_seek_errors() {
        assert_eq!(
            read_log_excerpt(&mut Cursor::new(b"abc"), 0, 4)
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof,
        );
        struct BrokenLog {
            seek_fails: bool,
        }
        impl Read for BrokenLog {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                assert!(!self.seek_fails);
                Err(io::ErrorKind::PermissionDenied.into())
            }
        }
        impl Seek for BrokenLog {
            fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
                assert_eq!(from, SeekFrom::Start(7));
                if self.seek_fails {
                    Err(io::ErrorKind::Unsupported.into())
                } else {
                    Ok(7)
                }
            }
        }
        for (seek_fails, kind) in [
            (true, io::ErrorKind::Unsupported),
            (false, io::ErrorKind::PermissionDenied),
        ] {
            assert_eq!(
                read_log_excerpt(&mut BrokenLog { seek_fails }, 7, 10)
                    .unwrap_err()
                    .kind(),
                kind
            );
        }
        let excerpt = failure_log_excerpt(Err(io::Error::other("reader unavailable")), Ok(1));
        assert_eq!(excerpt, "Log excerpt unavailable: reader unavailable");
    }

    #[cfg(unix)]
    #[test]
    fn distinguishes_pinned_and_reopened_handles_after_a_path_replacement() {
        use std::fs;

        let directory =
            std::env::temp_dir().join(format!("wing-log-reader-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let result = (|| {
            let path = directory.join("gateway.log");
            let (mut writer, pinned) = open_log_with_cloned_reader(&path)?;
            writer.write_all(b"OLD\n")?;
            let begin = writer.metadata()?.len();
            fs::rename(&path, directory.join("old.log"))?;
            fs::write(&path, b"OTHER\n")?;
            writer.write_all(b"FINAL\n")?;
            let excerpt = failure_log_excerpt(pinned, Ok(begin));
            let changed = open_log_reader(&path, &writer).unwrap_err();
            let directory_error = open_log_reader(&directory, &writer).unwrap_err();
            Ok::<_, io::Error>((excerpt, changed.to_string(), directory_error.to_string()))
        })();
        fs::remove_dir_all(&directory).unwrap();
        let (excerpt, changed, directory_error) = result.unwrap();
        assert_eq!(excerpt, "FINAL");
        assert_eq!(changed, "log file changed while opening");
        assert_eq!(directory_error, "not a regular file");
    }

    #[cfg(unix)]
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
