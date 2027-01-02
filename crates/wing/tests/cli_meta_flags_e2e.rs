//! Help and version must finish locally even when argv enables the stdio SDK filter.

use std::process::Output;
use std::sync::{Arc, Mutex};

use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;

#[path = "common/e2e.rs"]
#[allow(dead_code)]
mod e2e;

use e2e::{RUN_TIMEOUT, read_request, request_path, send_json_with_status, start_fake_gateway};

#[derive(Debug)]
struct Invocation {
    output: Output,
    connections: usize,
    requests: Vec<String>,
}

async fn invoke(tag: &str, args: &[&str]) -> Invocation {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (accepted, mut connections) = mpsc::unbounded_channel();
    let (wing_home, port) = start_fake_gateway(
        "wing-cli-meta",
        tag,
        Arc::clone(&requests),
        move |mut stream, requests| {
            accepted.send(stream.peer_addr().unwrap()).unwrap();
            async move {
                let mut buf = Vec::new();
                while let Some((head, _)) = read_request(&mut stream, &mut buf).await {
                    let method = head.split_whitespace().next().unwrap();
                    let path = request_path(&head);
                    requests.lock().unwrap().push(format!("{method} {path}"));
                    let (status, body) = if method == "GET" && path == "/api/health" {
                        (
                            "200 OK",
                            r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#,
                        )
                    } else {
                        ("503 Service Unavailable", r#"{"detail":"synthetic rejection"}"#)
                    };
                    if send_json_with_status(&mut stream, status, body).await.is_err() {
                        break;
                    }
                }
            }
        },
    )
    .await;

    let home = wing_home.join("user");
    let cwd = wing_home.join("work");
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(&cwd).unwrap();
    // Clear inherited gateway, proxy, and output settings so both invocations use the same fixture.
    let result = timeout(
        RUN_TIMEOUT,
        e2e::wing_command(args, &wing_home)
            .env_clear()
            .env("WING_HOME", &wing_home)
            .env("HOME", &home)
            .current_dir(&cwd)
            .output(),
    )
    .await;
    std::fs::remove_dir_all(&wing_home).unwrap();
    let output = result
        .unwrap_or_else(|_| panic!("wing {args:?} timed out"))
        .unwrap();

    // Accept a marker after the child exits to drain earlier connections, even without HTTP.
    let connection_count = timeout(RUN_TIMEOUT, async {
        let marker = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let marker_address = marker.local_addr().unwrap();
        let mut count = 0;
        while connections.recv().await.unwrap() != marker_address {
            count += 1;
        }
        count
    })
    .await
    .expect("fake gateway did not accept the marker connection");

    let requests = requests.lock().unwrap().clone();
    Invocation {
        output,
        connections: connection_count,
        requests,
    }
}

#[tokio::test]
async fn meta_flags_match_native_clap_without_contacting_the_gateway() {
    let cases: &[(&[&str], &[&str])] = &[
        (&["-p", "probe", "--help"], &["--help"]),
        (&["--prompt=probe", "-h"], &["-h"]),
        (
            &["--input-format", "stream-json", "--version"],
            &["--version"],
        ),
        (&["-p", "probe", "-V"], &["-V"]),
        (&["run", "-p", "probe", "--help"], &["run", "--help"]),
        (
            &[
                "wake",
                "--in",
                "5m",
                "--to",
                "synthetic",
                "-p",
                "probe",
                "-h",
            ],
            &["wake", "-h"],
        ),
        (&["run", "-p", "probe", "--version"], &["run", "--version"]),
        (&["--help", "run", "-p", "probe"], &["--help"]),
        (&["--version", "-p", "probe"], &["--version"]),
        (&["run", "--help", "-p", "probe"], &["run", "--help"]),
        (
            &[
                "wake",
                "-h",
                "--in",
                "5m",
                "--to",
                "synthetic",
                "-p",
                "probe",
            ],
            &["wake", "-h"],
        ),
    ];
    let mut failures = Vec::new();
    for (index, &(args, native_args)) in cases.iter().enumerate() {
        let native = invoke(&format!("native-{index}"), native_args).await;
        assert_eq!(native.connections, 0, "native {native_args:?}");
        assert!(native.requests.is_empty(), "native {native_args:?}");
        let rejects_version = native_args == ["run", "--version"];
        if rejects_version {
            assert_eq!(native.output.status.code(), Some(2));
            assert!(native.output.stdout.is_empty());
            assert!(String::from_utf8_lossy(&native.output.stderr).contains("--version"));
        } else {
            assert_eq!(
                native.output.status.code(),
                Some(0),
                "native {native_args:?}"
            );
            assert!(native.output.stderr.is_empty(), "native {native_args:?}");
            assert!(!native.output.stdout.is_empty(), "native {native_args:?}");
        }

        let actual = invoke(&format!("filtered-{index}"), args).await;
        let matches_native = if rejects_version {
            actual.output.status.code() == Some(2)
                && actual.output.stdout.is_empty()
                && String::from_utf8_lossy(&actual.output.stderr).contains("--version")
        } else {
            actual.output == native.output
        };
        if !matches_native || actual.connections != 0 || !actual.requests.is_empty() {
            failures.push(format!(
                "{args:?}: exit {:?}, stdout {} bytes, stderr {:?}, {} connections, requests {:?}; expected native {native_args:?} output (exit {:?}) and zero gateway access",
                actual.output.status.code(),
                actual.output.stdout.len(),
                String::from_utf8_lossy(&actual.output.stderr),
                actual.connections,
                actual.requests,
                native.output.status.code(),
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn run_and_wake_still_dispatch_without_meta_flags() {
    let cases: &[(&[&str], &str)] = &[
        (&["run", "-p", "probe"], "POST /api/session/create"),
        (
            &["wake", "--in", "5m", "--to", "synthetic", "-p", "probe"],
            "POST /api/wake/create",
        ),
    ];
    for (index, &(args, creation)) in cases.iter().enumerate() {
        let actual = invoke(&format!("dispatch-{index}"), args).await;
        assert!(actual.output.status.code().is_some_and(|code| code != 0));
        assert_eq!(actual.requests, ["GET /api/health", creation], "{args:?}");
    }
}
