use std::process::ExitCode;

use clap::Parser;
use wing_gateway::platform::{BindAddress, run};

fn main() -> ExitCode {
    start(BindAddress::parse())
}

#[tokio::main]
async fn start(address: BindAddress) -> ExitCode {
    match run(address).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("wing-gateway: {error}");
            ExitCode::from(error.exit_code())
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        net::TcpListener,
        process::Command,
        time::{Duration, Instant},
    };

    use super::*;

    const CHILD: &str = "WING_BOOT_ENTRY_TEST_CASE";
    const MINIMAL: &str = include_str!("config/fixtures/minimal.yaml");

    #[test]
    fn gateway_entry_uses_real_boot_and_releases_port() {
        if let Ok(case) = std::env::var(CHILD) {
            let endpoint = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = endpoint.local_addr().unwrap().port();
            match case.as_str() {
                "invalid-port" => assert_eq!(start(BindAddress::default()), ExitCode::FAILURE),
                "occupied" | "lockout" => {
                    assert_eq!(
                        start(BindAddress {
                            host: None,
                            port: Some(port)
                        }),
                        ExitCode::FAILURE
                    );
                    drop(endpoint);
                    let paths = wing_gateway::platform::resolve_paths().unwrap();
                    assert!(
                        wing_gateway::platform::InstanceLock::acquire(&paths, "127.0.0.1", port)
                            .is_ok()
                    );
                }
                _ => {
                    drop(endpoint);
                    let request = std::thread::spawn(move || {
                        let checked = std::panic::catch_unwind(|| verify_routes(port, &case));
                        let response = http_request(port, "POST", "/api/shutdown");
                        if let Err(panic) = checked {
                            std::panic::resume_unwind(panic);
                        }
                        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
                        assert!(response.contains("shutting_down"), "{response}");
                    });
                    assert_eq!(
                        start(BindAddress {
                            host: None,
                            port: Some(port)
                        }),
                        ExitCode::SUCCESS
                    );
                    request.join().unwrap();
                    assert!(TcpListener::bind(("127.0.0.1", port)).is_ok());
                }
            }
            return;
        }
        for (case, yaml) in [
            ("invalid-port", format!("{MINIMAL}\ngateway: {{port: -1}}")),
            ("occupied", MINIMAL.into()),
            (
                "lockout",
                format!("{MINIMAL}\ngateway: {{auth: {{enabled: true, keys: []}}}}"),
            ),
            ("invalid", "gateway: 42".into()),
            ("normal", MINIMAL.into()),
            ("database-unavailable", MINIMAL.into()),
            (
                "runtime-failure",
                format!("{MINIMAL}\nsessions: {{archive: {{startup_delay_seconds: 1.0e30}}}}"),
            ),
            ("repair", "providers: [".into()),
            ("missing", String::new()),
        ] {
            let root = tempfile::tempdir().unwrap();
            let wing = root.path().join("wing");
            std::fs::create_dir_all(wing.join("core")).unwrap();
            if case == "database-unavailable" {
                std::fs::create_dir(wing.join("core/wing.db")).unwrap();
            }
            if case != "missing" {
                std::fs::write(wing.join("core/config.yaml"), yaml).unwrap();
            }
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::gateway_entry_uses_real_boot_and_releases_port",
                    "--nocapture",
                ])
                .env(CHILD, case)
                .env("HOME", root.path())
                .env("WING_HOME", wing)
                .env("WING_SESSIONS_PATH", root.path().join("sessions"))
                .output()
                .unwrap();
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
        if matches!(case, "normal" | "database-unavailable") {
            assert!(settings.contains("\"setup_mode\":false"), "{settings}");
            assert!(
                tools.starts_with("HTTP/1.1 200") && tools.contains("Bash"),
                "{tools}"
            );
            let usage = http_request(port, "GET", "/api/usage");
            assert!(usage.starts_with("HTTP/1.1 200"), "{usage}");
            let metrics = http_request(port, "GET", "/metrics");
            let db_ready = if case == "normal" { 1 } else { 0 };
            assert!(
                metrics.contains(&format!("wing_db_ready {db_ready}")),
                "{metrics}"
            );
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
                assert!(settings.contains("runtime: operations"), "{settings}");
                assert!(status.contains("runtime: operations"), "{status}");
            }
        }
    }

    fn http_request(port: u16, method: &str, path: &str) -> String {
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
        write!(socket, "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        response
    }
}
