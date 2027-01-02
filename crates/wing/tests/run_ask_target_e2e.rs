//! A directed Ask answer without its session must fail before gateway contact.

use std::io::ErrorKind;
use std::net::TcpListener;
use std::time::Duration;

mod common;

use common::e2e::wing_command;

#[tokio::test]
async fn directed_answer_without_resume_is_rejected_before_connecting() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let home = std::env::temp_dir().join(format!("wing-run-ask-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(home.join("core")).unwrap();
    std::fs::write(
        home.join("core/config.yaml"),
        format!("gateway:\n  host: 127.0.0.1\n  port: {port}\n"),
    )
    .unwrap();

    let cases: &[&[&str]] = &[
        &["run", "-p", "private-answer", "--tool-call-id", "call-42"],
        &[
            "run",
            "-p",
            "",
            "--tool-call-id=call-42",
            "--json",
            "--title",
            "synthetic",
            "--tag",
            "trial",
            "--notify-to",
            "parent-A",
        ],
        &["run", "-p", "private-answer", "--tool-call-id="],
    ];
    let mut outputs = Vec::new();
    for args in cases {
        let mut command = wing_command(args, &home);
        command
            .env_clear()
            .env("HOME", &home)
            .env("WING_HOME", &home)
            .env("WING_SESSION_ID", "parent-A")
            .env("WING_GATEWAY_CMD", home.join("no-gateway"))
            .current_dir(&home);
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        outputs.push(tokio::time::timeout(Duration::from_secs(8), command.output()).await);
    }
    std::fs::remove_dir_all(&home).unwrap();

    // The listener's queue records even a connection that sent no HTTP bytes.
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    for (args, output) in cases.iter().zip(outputs) {
        let output = output.expect("wing timed out").unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{args:?}: {:?}", output.stdout);
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert!(stderr.starts_with("wing run error: "), "{stderr}");
        assert!(
            stderr.contains("--tool-call-id requires -r/--resume"),
            "{stderr}"
        );
        assert!(
            stderr.contains("wing run -r <sid> --tool-call-id <id> -p <answer>"),
            "{stderr}"
        );
        assert!(stderr.contains("wing asks <sid>"), "{stderr}");
        assert!(!stderr.contains("private-answer"), "{stderr}");
    }
}
