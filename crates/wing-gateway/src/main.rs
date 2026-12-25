use std::{ffi::OsString, process::ExitCode};

use clap::Parser;
use wing_gateway::platform::{
    BindAddress, ShutdownReason, StartupError, report_startup_error_if_console_unavailable,
    run_with_shutdown_reason,
};

fn main() -> ExitCode {
    entry(std::env::args_os(), process_exit)
}

fn entry(
    args: impl IntoIterator<Item = impl Into<OsString> + Clone>,
    finish: fn(ShutdownReason) -> ExitCode,
) -> ExitCode {
    let mut args = args.into_iter().map(Into::into).peekable();
    let program = args.next();
    if args.peek().is_some_and(|value| value == "--check-cutback") {
        args.next();
        if args.next().is_some() {
            eprintln!("usage: wing-gateway --check-cutback");
            return ExitCode::from(2);
        }
        return check_cutback();
    }
    match start(BindAddress::parse_from(program.into_iter().chain(args))) {
        Ok(reason) => finish(reason),
        Err(error) => {
            report_startup_error_if_console_unavailable(&error);
            ExitCode::from(error.exit_code())
        }
    }
}

fn check_cutback() -> ExitCode {
    use wing_gateway::{platform, storage::cutback};

    let result = platform::resolve_paths()
        .map_err(|error| cutback::CutbackError::Refused(error.into()))
        .and_then(|paths| cutback::check(&paths));
    match result {
        Ok(paths) => {
            println!(
                "Cutback check passed for core {:?} and sessions {:?}.",
                paths.core, paths.sessions
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!(
                "Cutback check refused: {error}\nKeep writers stopped. Recover this data using the Rust gateway and check again, or restore a complete, verified backup."
            );
            let code = if matches!(error, cutback::CutbackError::Locked(_)) {
                platform::INSTANCE_LOCKED
            } else {
                1
            };
            ExitCode::from(code)
        }
    }
}

#[tokio::main]
async fn start(address: BindAddress) -> Result<ShutdownReason, StartupError> {
    wing_gateway::config::fleet::init_websocket_handshake_limits()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
    run_with_shutdown_reason(address).await
}

fn process_exit(reason: ShutdownReason) -> ExitCode {
    match reason {
        #[cfg(unix)]
        ShutdownReason::Http => terminate_after_http(nix::sys::signal::raise),
        _ => ExitCode::SUCCESS,
    }
}

#[cfg(unix)]
fn terminate_after_http(deliver: fn(nix::sys::signal::Signal) -> nix::Result<()>) -> ExitCode {
    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};

    let signal = Signal::SIGTERM;
    let action = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
    // This process-only path runs after the gateway runtime has finished and been dropped.
    let result = unsafe { sigaction(signal, &action) }
        .and_then(|_| SigSet::from(signal).thread_unblock())
        .and_then(|()| deliver(signal));
    eprintln!(
        "wing-gateway: SIGTERM did not terminate the process after HTTP shutdown ({result:?})"
    );
    ExitCode::FAILURE
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        net::TcpListener,
        os::unix::process::ExitStatusExt,
        process::Command,
        time::{Duration, Instant},
    };

    use nix::{
        sys::signal::{Signal, kill},
        unistd::getpid,
    };

    use super::*;

    const CHILD: &str = "WING_BOOT_ENTRY_TEST_CASE";
    const MINIMAL: &str = include_str!("config/fixtures/minimal.yaml");

    fn entry(args: impl IntoIterator<Item = impl Into<OsString> + Clone>) -> ExitCode {
        super::entry(args, |_| ExitCode::SUCCESS)
    }

    #[test]
    fn http_shutdown_terminates_process_after_cleanup_with_sigterm() {
        const PORT: &str = "WING_HTTP_EXIT_TEST_PORT";
        if let Ok(port) = std::env::var(PORT) {
            nix::sys::signal::SigSet::from(Signal::SIGTERM)
                .thread_block()
                .unwrap();
            let outcome = super::entry(["wing-gateway", "-p", &port], process_exit);
            panic!("HTTP shutdown returned {outcome:?}");
        }

        let root = tempfile::tempdir().unwrap();
        let wing = root.path().join("wing");
        let paths = wing_gateway::boundary::config::Paths {
            core: wing.join("core"),
            sessions: root.path().join("sessions"),
        };
        std::fs::create_dir_all(&paths.core).unwrap();
        std::fs::write(paths.core.join("config.yaml"), MINIMAL).unwrap();
        let held = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        drop(held);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::http_shutdown_terminates_process_after_cleanup_with_sigterm",
                "--nocapture",
            ])
            .env(PORT, port.to_string())
            .env("HOME", root.path())
            .env("WING_HOME", wing)
            .env("WING_SESSIONS_PATH", &paths.sessions)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let ready = http_request(port, "GET", "/api/tools");
        assert!(ready.starts_with("HTTP/1.1 200"), "{ready}");
        for sidecar in ["wing.db-wal", "wing.db-shm"] {
            assert!(paths.core.join(sidecar).is_file(), "missing {sidecar}");
        }
        let shutdown = http_request(port, "POST", "/api/shutdown");
        assert!(shutdown.starts_with("HTTP/1.1 200") && shutdown.contains("shutting_down"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("HTTP shutdown did not terminate the gateway process");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.signal(),
            Some(Signal::SIGTERM as i32),
            "{stderr}"
        );
        assert!(
            stderr.contains("shutdown finished (reason=http, settled=true)"),
            "{stderr}"
        );
        for sidecar in ["wing.db-wal", "wing.db-shm"] {
            assert!(!paths.core.join(sidecar).exists(), "left hot {sidecar}");
        }
        assert!(TcpListener::bind(("127.0.0.1", port)).is_ok());
        assert!(wing_gateway::platform::InstanceLock::acquire(&paths, "127.0.0.1", port).is_ok());
    }

    #[test]
    fn undeliverable_sigterm_returns_a_reported_failure() {
        use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, sigaction};

        const CHILD: &str = "WING_EXIT_SIGNAL_FAILURE_TEST";
        if std::env::var_os(CHILD).is_some() {
            let signal = Signal::SIGTERM;
            let ignored = SigAction::new(SigHandler::SigIgn, SaFlags::empty(), SigSet::empty());
            unsafe { sigaction(signal, &ignored) }.unwrap();
            SigSet::from(signal).thread_block().unwrap();
            let outcome = terminate_after_http(|signal| {
                assert_eq!(signal, Signal::SIGTERM);
                assert!(!SigSet::thread_get_mask().unwrap().contains(signal));
                let default = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
                assert!(matches!(
                    unsafe { sigaction(signal, &default) }.unwrap().handler(),
                    SigHandler::SigDfl
                ));
                Err(nix::errno::Errno::EPERM)
            });
            assert_eq!(outcome, ExitCode::FAILURE);
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::undeliverable_sigterm_returns_a_reported_failure",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stderr.contains("EPERM"),
            "{stderr}"
        );
    }

    #[test]
    fn storage_cutback_entry_checks_without_starting_a_gateway() {
        const CHECK_CHILD: &str = "WING_CUTBACK_ENTRY_TEST_CASE";
        if let Ok(case) = std::env::var(CHECK_CHILD) {
            let mut argv = vec!["wing-gateway", "--check-cutback"];
            if case == "usage" {
                argv.push("--port");
            }
            let result = entry(argv);
            let code = match case.as_str() {
                "usage" => 2,
                "occupied" => 75,
                "missing" | "invalid-home" => 1,
                _ => 0,
            };
            assert_eq!(result, ExitCode::from(code));
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let wing = root.path().join("wing");
        let paths = wing_gateway::boundary::config::Paths {
            core: wing.join("core"),
            sessions: root.path().join("custom-sessions"),
        };
        let run = |case: &str, expected: &str| {
            let (home, sessions) = match case {
                "invalid-home" => (
                    std::path::Path::new("~wing_cutback_missing_4f15"),
                    &paths.sessions,
                ),
                _ => (wing.as_path(), &paths.sessions),
            };
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::storage_cutback_entry_checks_without_starting_a_gateway",
                    "--nocapture",
                ])
                .env(CHECK_CHILD, case)
                .env("HOME", root.path())
                .env("WING_HOME", home)
                .env("WING_SESSIONS_PATH", sessions)
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                output.status.success() && text.contains(expected),
                "{case}: {text}"
            );
            assert!(!text.contains("listening on"));
        };
        run("usage", "usage:");
        run("missing", "refused");
        run("invalid-home", "refused");
        assert!(!wing.exists());
        let lock = wing_gateway::platform::InstanceLock::acquire(&paths, "fixture", 0).unwrap();
        std::fs::write(paths.core.join("config.yaml"), MINIMAL).unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let storage = wing_gateway::storage::open(
                    paths.clone(),
                    wing_gateway::boundary::CancellationToken::new(),
                )
                .await
                .unwrap();
                storage.shutdown.shutdown().await.unwrap();
            });
        run("occupied", "另一个 wing-gateway");
        drop(lock);
        run("clean", "Cutback check passed");
    }

    #[test]
    fn gateway_entry_uses_real_boot_and_releases_port() {
        if let Ok(case) = std::env::var(CHILD) {
            let endpoint = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = endpoint.local_addr().unwrap().port();
            let port_arg = port.to_string();
            let argv = ["wing-gateway", "-H", "127.0.0.1", "-p", &port_arg];
            match case.as_str() {
                "invalid-cli" => {
                    let exit = entry(["wing-gateway", "--port", "65536"]);
                    panic!("invalid CLI port returned {exit:?} instead of exiting");
                }
                "invalid-port" => {
                    assert_eq!(entry(["wing-gateway"]), ExitCode::FAILURE);
                    drop(endpoint);
                }
                "occupied" | "lockout" => {
                    assert_eq!(entry(argv), ExitCode::FAILURE);
                    drop(endpoint);
                }
                _ => {
                    drop(endpoint);
                    let signal = match case.as_str() {
                        "sigint" => Some(Signal::SIGINT),
                        "sigterm" => Some(Signal::SIGTERM),
                        _ => None,
                    };
                    let process_entry = case == "sigterm";
                    if process_entry {
                        let paths = wing_gateway::platform::resolve_paths().unwrap();
                        std::fs::write(
                            paths.core.join("config.yaml"),
                            format!("{MINIMAL}\ngateway: {{host: 127.0.0.1, port: {port}}}\n"),
                        )
                        .unwrap();
                    }
                    let (stopped, stop_ack) = std::sync::mpsc::channel();
                    let request = std::thread::spawn(move || {
                        let checked = std::panic::catch_unwind(|| verify_routes(port, &case));
                        if let Some(signal) = signal {
                            kill(getpid(), signal).unwrap();
                            if stop_ack.recv_timeout(Duration::from_secs(5)).is_err() {
                                http_request(port, "POST", "/api/shutdown");
                                panic!("gateway did not exit after {signal}");
                            }
                        } else {
                            let response = http_request(port, "POST", "/api/shutdown");
                            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
                            assert!(response.contains("shutting_down"), "{response}");
                        }
                        if let Err(panic) = checked {
                            std::panic::resume_unwind(panic);
                        }
                    });
                    let exit = if process_entry { main() } else { entry(argv) };
                    if signal.is_some() {
                        let _ = stopped.send(());
                    }
                    request.join().unwrap();
                    assert_eq!(exit, ExitCode::SUCCESS);
                    assert!(TcpListener::bind(("127.0.0.1", port)).is_ok());
                }
            }
            let paths = wing_gateway::platform::resolve_paths().unwrap();
            assert!(
                wing_gateway::platform::InstanceLock::acquire(&paths, "127.0.0.1", port).is_ok()
            );
            for sidecar in ["wing.db-wal", "wing.db-shm"] {
                assert!(!paths.core.join(sidecar).exists(), "left hot {sidecar}");
            }
            return;
        }
        for (case, yaml) in [
            ("invalid-cli", MINIMAL.into()),
            ("invalid-port", format!("{MINIMAL}\ngateway: {{port: -1}}")),
            ("occupied", MINIMAL.into()),
            (
                "lockout",
                format!("{MINIMAL}\ngateway: {{auth: {{enabled: true, keys: []}}}}"),
            ),
            ("invalid", "gateway: 42".into()),
            ("normal", MINIMAL.into()),
            (
                "long-archive-delay",
                format!("{MINIMAL}\nsessions: {{archive: {{startup_delay_seconds: 1e30}}}}"),
            ),
            ("sigint", MINIMAL.into()),
            ("sigterm", MINIMAL.into()),
            ("database-unavailable", MINIMAL.into()),
            ("runtime-failure", "providers: [".into()),
            ("cold-default-obstacle", MINIMAL.into()),
            ("repair", "providers: [".into()),
            ("missing", String::new()),
        ] {
            let root = tempfile::tempdir().unwrap();
            let wing = root.path().join("wing");
            std::fs::create_dir_all(wing.join("core")).unwrap();
            if case == "database-unavailable" {
                std::fs::create_dir(wing.join("core/wing.db")).unwrap();
            }
            if case == "cold-default-obstacle" {
                std::fs::write(wing.join("core/sessions"), "cold default obstacle").unwrap();
            }
            if case != "missing" {
                std::fs::write(wing.join("core/config.yaml"), yaml).unwrap();
            }
            let mut child = Command::new(std::env::current_exe().unwrap());
            // The SIGTERM case passes the child process's own argv through production main.
            if case != "sigterm" {
                child.args([
                    "--exact",
                    "tests::gateway_entry_uses_real_boot_and_releases_port",
                    "--nocapture",
                ]);
            }
            if case == "cold-default-obstacle" {
                child.env_remove("WING_SESSIONS_PATH");
            } else {
                child.env("WING_SESSIONS_PATH", root.path().join("sessions"));
            }
            let output = child
                .env(CHILD, case)
                .env("HOME", root.path())
                .env("WING_HOME", wing)
                .env_remove("WING_SESSION_ID")
                .env_remove("WING_MODEL_NAME")
                .env_remove("WING_WORKSPACE")
                .output()
                .unwrap();
            if case == "invalid-cli" {
                assert_eq!(output.status.code(), Some(2));
                assert!(String::from_utf8_lossy(&output.stderr).contains("65536"));
                continue;
            }
            if case == "lockout" {
                assert!(String::from_utf8_lossy(&output.stderr).contains("keys list is empty"));
            }
            assert!(
                output.status.success(),
                "{case}: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    fn verify_routes(port: u16, case: &str) {
        let settings = http_request(port, "GET", "/api/settings/get");
        assert!(settings.starts_with("HTTP/1.1 200"), "{settings}");
        let status = http_request(port, "GET", "/api/settings/status");
        let tools = http_request(port, "GET", "/api/tools");
        for (path, marker) in [
            ("/openapi.json", "Wing Gateway API"),
            ("/docs", "Swagger UI"),
            ("/redoc", "ReDoc"),
        ] {
            let response = http_request(port, "GET", path);
            assert!(
                response.starts_with("HTTP/1.1 200") && response.contains(marker),
                "{path}"
            );
        }
        if case == "cold-default-obstacle" {
            let paths = wing_gateway::platform::resolve_paths().unwrap();
            assert!(paths.sessions.is_file());
            assert!(status.contains("runtime: storage: Unavailable"), "{status}");
            assert!(tools.starts_with("HTTP/1.1 503"), "{tools}");
            std::fs::remove_file(&paths.sessions).unwrap();
            let status: serde_json::Value =
                serde_json::from_str(status.split_once("\r\n\r\n").unwrap().1).unwrap();
            let document: serde_json::Value = serde_yaml_ng::from_str(MINIMAL).unwrap();
            let repaired = send_http(
                port,
                "POST",
                "/api/settings/set",
                &serde_json::json!({"base": status["fingerprint"], "document": document})
                    .to_string(),
            );
            assert!(
                repaired.starts_with("HTTP/1.1 200")
                    && repaired.contains("\"setup_mode_exited\":true"),
                "{repaired}"
            );
            assert!(http_request(port, "GET", "/api/tools").starts_with("HTTP/1.1 200"));
            assert!(paths.sessions.join(".gateway.lock").is_file());
            return;
        }
        if matches!(
            case,
            "normal" | "sigint" | "sigterm" | "database-unavailable" | "long-archive-delay"
        ) {
            assert!(settings.contains("\"setup_mode\":false"), "{settings}");
            assert!(
                tools.starts_with("HTTP/1.1 200") && tools.contains("Bash"),
                "{tools}"
            );
            let usage = http_request(port, "GET", "/api/usage");
            assert!(usage.starts_with("HTTP/1.1 200"), "{usage}");
            if case == "database-unavailable" {
                assert!(usage.contains("\"llm_calls\":0"), "{usage}");
            }
            let metrics = http_request(port, "GET", "/metrics");
            let db_ready = format!("wing_db_ready {}", u8::from(case != "database-unavailable"));
            assert!(metrics.lines().any(|line| line == db_ready), "{metrics}");
            assert!(metrics.contains("/api/tools"), "{metrics}");
        } else {
            assert!(settings.contains("\"setup_mode\":true"), "{settings}");
            assert!(
                tools.starts_with("HTTP/1.1 503") && tools.contains("setup_mode"),
                "{tools}"
            );
            let metrics = http_request(port, "GET", "/metrics");
            assert!(
                metrics.starts_with("HTTP/1.1 200")
                    && metrics.contains("wing_gateway_setup_mode 1"),
                "{metrics}"
            );
            assert!(
                !metrics
                    .lines()
                    .any(|line| line.starts_with("wing_db_ready ")),
                "{metrics}"
            );
            if case == "runtime-failure" {
                let paths = wing_gateway::platform::resolve_paths().unwrap();
                assert!(!paths.core.join("wing.db-wal").exists());
                assert!(!paths.core.join("wing.db-shm").exists());
                assert!(
                    wing_gateway::platform::InstanceLock::acquire(&paths, "127.0.0.1", port)
                        .is_err()
                );
                let status: serde_json::Value =
                    serde_json::from_str(status.split_once("\r\n\r\n").unwrap().1).unwrap();
                let document: serde_json::Value = serde_yaml_ng::from_str(MINIMAL).unwrap();
                let save = |fingerprint: &serde_json::Value| {
                    send_http(
                        port,
                        "POST",
                        "/api/settings/set",
                        &serde_json::json!({
                            "base": fingerprint, "document": document,
                        })
                        .to_string(),
                    )
                };
                let held = paths.sessions.with_extension("held");
                std::fs::rename(&paths.sessions, &held).unwrap();
                std::fs::write(&paths.sessions, "isolated regular file").unwrap();
                let failed = save(&status["fingerprint"]);
                assert!(failed.starts_with("HTTP/1.1 200"), "{failed}");
                assert!(failed.contains("storage: Unavailable"), "{failed}");
                let status = http_request(port, "GET", "/api/settings/status");
                let status: serde_json::Value =
                    serde_json::from_str(status.split_once("\r\n\r\n").unwrap().1).unwrap();
                assert_eq!(status["setup_mode"], true);
                assert_eq!(status["problems"][0]["path"], serde_json::Value::Null);
                assert_eq!(
                    status["problems"][0]["message"],
                    "runtime: storage: Unavailable"
                );
                assert!(http_request(port, "GET", "/api/tools").starts_with("HTTP/1.1 503"));
                assert!(http_request(port, "GET", "/api/health").starts_with("HTTP/1.1 200"));
                std::fs::remove_file(&paths.sessions).unwrap();
                std::fs::rename(held, &paths.sessions).unwrap();
                let receipt = save(&status["fingerprint"]);
                assert!(
                    receipt.starts_with("HTTP/1.1 200")
                        && receipt.contains("\"setup_mode_exited\":true"),
                    "{receipt}"
                );
                let tools = http_request(port, "GET", "/api/tools");
                assert!(
                    tools.starts_with("HTTP/1.1 200") && tools.contains("Bash"),
                    "{tools}"
                );
                let reload = http_request(port, "POST", "/api/system/reload");
                assert!(reload.contains("rebuilt 1 provider(s)"), "{reload}");
            }
        }
    }

    fn http_request(port: u16, method: &str, path: &str) -> String {
        send_http(port, method, path, "")
    }

    fn send_http(port: u16, method: &str, path: &str, body: &str) -> String {
        use std::io::{Read, Write};
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut socket = loop {
            match std::net::TcpStream::connect(("127.0.0.1", port)) {
                Ok(socket) => break socket,
                Err(error) => {
                    assert!(Instant::now() < deadline, "gateway never listened: {error}");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(socket, "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        response
    }
}
