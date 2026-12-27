//! Run the real CLI against a short-lived launcher on an isolated, non-listening port.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use tokio::net::TcpSocket;

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

const LOG: &str = "core/logs/gateway.log";
const TRUNCATED: &str = "[Log excerpt truncated to the last 8 KiB and five lines]";
const REPLACED: &str = "[Invalid UTF-8 replaced]";

struct Fixture {
    home: PathBuf,
    port: u16,
    _port_reservation: TcpSocket,
}

impl Fixture {
    fn new(tag: &str, history: &[u8], output: &[u8], script: &str) -> Self {
        let (socket, port) = loop {
            let socket = TcpSocket::new_v4().unwrap();
            socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let port = socket.local_addr().unwrap().port();
            if port != 32523 {
                break (socket, port);
            }
        };
        let fixture = Self {
            home: e2e::scratch_home("wing-start-log", tag),
            port,
            _port_reservation: socket,
        };
        let home = &fixture.home;
        fs::write(
            home.join("core/config.yaml"),
            format!("gateway:\n  host: 127.0.0.1\n  port: {port}\n"),
        )
        .unwrap();
        fs::create_dir(home.join("core/logs")).unwrap();
        fs::write(home.join(LOG), history).unwrap();
        fs::write(home.join("output"), output).unwrap();
        let launcher = home.join("fake-gateway");
        fs::write(
            &launcher,
            format!("#!/bin/sh\nset -eu\nprintf . >> \"$HOME/attempts\"\n{script}\n"),
        )
        .unwrap();
        fs::set_permissions(launcher, fs::Permissions::from_mode(0o700)).unwrap();
        fixture
    }

    async fn run(&self, args: &[&str], status: u8, budget: Duration) -> String {
        let mut command = e2e::wing_command(args, &self.home);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("WING_HOME", &self.home)
            .env("WING_GATEWAY_CMD", self.home.join("fake-gateway"))
            .env("TOKIO_WORKER_THREADS", "2")
            .current_dir(&self.home);
        if let Some(profile_file) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile_file);
        }
        let output = tokio::time::timeout(budget, command.output())
            .await
            .expect("CLI exceeded its startup budget with scheduler allowance")
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{args:?}: {:?}", output.stdout);
        let error = format!("Gateway exited immediately (exit status: {status}):");
        assert_eq!(stderr.matches(&error).count(), 1, "{args:?}: {stderr}");
        let heading = format!(
            "Log appended since the last startup attempt ({}):\n",
            self.home.join(LOG).display()
        );
        let (before, excerpt) = stderr.split_once(&heading).expect(&stderr);
        assert!(before.ends_with(&format!("{error}\n")), "{stderr}");
        excerpt.strip_suffix('\n').unwrap().to_owned()
    }

    fn assert_log_and_attempts(&self, contents: &[u8], attempts: usize) {
        assert_eq!(fs::read(self.home.join(LOG)).unwrap(), contents);
        assert_eq!(
            fs::read(self.home.join("attempts")).unwrap(),
            vec![b'.'; attempts]
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[tokio::test]
async fn explicit_and_automatic_start_show_only_the_current_log_tail() {
    let long_line = [vec![b'x'; 128 * 1024], b"NEW_END\n".to_vec()].concat();
    let long_excerpt = format!("{TRUNCATED}\n{}NEW_END", "x".repeat(8192 - 8));
    let bad_new_excerpt = format!("{REPLACED}\nNEW_1\n\u{fffd}\nNEW_3");
    let six_lines_excerpt = format!("{TRUNCATED}\nNEW_2\nNEW_3\nNEW_4\nNEW_5\nNEW_6");
    let cases: [(&str, &[u8], &[u8], &str); 7] = [
        ("silent", b"OLD_A\nOLD_B\n", b"", "No new log output."),
        ("two", b"OLD_A\nOLD_B\n", b"NEW_1\nNEW_2\n", "NEW_1\nNEW_2"),
        (
            "bad-history",
            b"OLD_\xff\n",
            b"NEW_1\nNEW_2\n",
            "NEW_1\nNEW_2",
        ),
        ("bad-new", b"", b"NEW_1\n\xff\nNEW_3\n", &bad_new_excerpt),
        (
            "six",
            b"OLD\n",
            b"NEW_1\nNEW_2\nNEW_3\nNEW_4\nNEW_5\nNEW_6\n",
            &six_lines_excerpt,
        ),
        ("no-lf", b"OLD", b"NEW", "NEW"),
        ("long", b"", &long_line, &long_excerpt),
    ];
    for (tag, history, output, expected) in cases {
        for entry in ["start", "tools"] {
            let fixture = Fixture::new(
                &format!("{tag}-{entry}"),
                history,
                output,
                "/bin/cat \"$HOME/output\" >&2\nexit 2",
            );
            let port = fixture.port.to_string();
            let args: &[&str] = if entry == "start" {
                &["start", "--host", "127.0.0.1", "--port", &port]
            } else {
                &["tools", "--json"]
            };
            assert_eq!(
                fixture.run(args, 2, Duration::from_secs(4)).await,
                expected,
                "{tag}/{entry}"
            );
            fixture.assert_log_and_attempts(&[history, output].concat(), 1);
        }
    }
}

#[tokio::test]
async fn default_tui_and_acp_report_start_failure_before_writing_stdout() {
    for (tag, args) in [("tui", &[][..]), ("acp", &["acp"][..])] {
        let fixture = Fixture::new(
            tag,
            b"OLD\n",
            b"FINAL\n",
            "/bin/cat \"$HOME/output\" >&2\nexit 2",
        );
        assert_eq!(fixture.run(args, 2, Duration::from_secs(4)).await, "FINAL");
        fixture.assert_log_and_attempts(b"OLD\nFINAL\n", 1);
    }
}

#[tokio::test]
async fn a_nonempty_log_window_with_only_control_bytes_explains_the_empty_excerpt() {
    let fixture = Fixture::new(
        "control-bytes",
        b"OLD\n",
        b"\x00\t\n",
        "/bin/cat \"$HOME/output\" >&2\nexit 2",
    );
    assert_eq!(
        fixture.run(&["start"], 2, Duration::from_secs(4)).await,
        "No displayable text in the log excerpt.",
    );
    fixture.assert_log_and_attempts(b"OLD\n\x00\t\n", 1);
}

#[tokio::test]
async fn mixed_control_bytes_are_replaced_without_flattening_log_lines() {
    let output = b"A\x1bB\rC\x00D\xC2\x85E\r\nNEXT\n";
    let fixture = Fixture::new(
        "mixed-controls",
        b"OLD\n",
        output,
        "/bin/cat \"$HOME/output\" >&2\nexit 2",
    );
    assert_eq!(
        fixture
            .run(&["tools", "--json"], 2, Duration::from_secs(4))
            .await,
        "A B C D E\nNEXT",
    );
    fixture.assert_log_and_attempts(&[&b"OLD\n"[..], output].concat(), 1);
}

#[tokio::test]
async fn retry_resets_the_start_offset_even_if_the_final_attempt_is_silent() {
    for args in [&["start"][..], &["tools", "--json"], &["restart", "--json"]] {
        for (tag, output, expected) in [
            ("silent", &b""[..], "No new log output."),
            ("output", &b"FINAL\n"[..], "FINAL"),
        ] {
            let fixture = Fixture::new(
                &format!("retry-{}-{tag}", args[0]),
                b"OLD\n",
                output,
                r#"if [ "$(/bin/cat "$HOME/attempts")" = . ]; then
    printf 'BUSY\n' >&2
    exit 75
fi
/bin/cat "$HOME/output"
exit 2"#,
            );
            assert_eq!(
                fixture.run(args, 2, Duration::from_millis(6500)).await,
                expected
            );
            fixture.assert_log_and_attempts(&[&b"OLD\nBUSY\n"[..], output].concat(), 2);
        }
    }
}

#[tokio::test]
async fn persistent_lock_failure_shows_the_last_attempt_within_the_shared_budget() {
    let fixture = Fixture::new(
        "persistent-lock",
        b"OLD\n",
        b"",
        "printf 'BUSY%s\\n' \"$(/bin/cat \"$HOME/attempts\")\" >&2\nexit 75",
    );
    let excerpt = fixture
        .run(&["start"], 75, Duration::from_millis(6500))
        .await;
    let attempts = fs::read(fixture.home.join("attempts")).unwrap().len();
    assert!((2..=7).contains(&attempts), "attempts: {attempts}");
    assert_eq!(excerpt, format!("BUSY{}", ".".repeat(attempts)));
    let mut expected = String::from("OLD\n");
    for attempt in 1..=attempts {
        expected.push_str(&format!("BUSY{}\n", ".".repeat(attempt)));
    }
    fixture.assert_log_and_attempts(expected.as_bytes(), attempts);
}

#[tokio::test]
async fn the_diagnostic_reads_the_original_log_after_a_path_replacement() {
    let fixture = Fixture::new(
        "replace",
        b"OLD\n",
        b"",
        r#"/bin/mv "$WING_HOME/core/logs/gateway.log" "$WING_HOME/original"
printf 'REPLACEMENT\n' > "$WING_HOME/core/logs/gateway.log"
printf 'FINAL\n' >&2
exit 2"#,
    );
    assert_eq!(
        fixture.run(&["start"], 2, Duration::from_secs(4)).await,
        "FINAL"
    );
    assert_eq!(
        fs::read(fixture.home.join("original")).unwrap(),
        b"OLD\nFINAL\n"
    );
    fixture.assert_log_and_attempts(b"REPLACEMENT\n", 1);
}

#[tokio::test]
async fn a_log_shortened_below_the_start_offset_is_reported_unavailable() {
    let fixture = Fixture::new(
        "shrink",
        b"OLD CONTENT\n",
        b"",
        r#": > "$WING_HOME/core/logs/gateway.log"
printf 'NEW\n' >&2
exit 2"#,
    );
    let excerpt = fixture.run(&["start"], 2, Duration::from_secs(4)).await;
    assert_eq!(
        excerpt,
        "Log excerpt unavailable: log file shrank during startup"
    );
    fixture.assert_log_and_attempts(b"NEW\n", 1);
}
