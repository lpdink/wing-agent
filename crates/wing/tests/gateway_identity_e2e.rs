//! End-to-end: a CLI under one `WING_HOME` refuses to claim, start or stop a
//! gateway that reads **another** `WING_HOME`.
//!
//! The unit tests in `cmd::gateway_identity` pin the comparison matrix; what
//! only a real process can show is the wiring around it — that every claiming
//! command actually goes through the judge, and what each one does when it
//! says no:
//!
//! 1. `wing ps` refuses (`wing ps error: …`, exit 1) and never asks the foreign
//!    gateway for its sessions (the production gateway's tasks);
//! 2. `wing stop` / `wing restart` refuse **before** posting `/api/shutdown`:
//!    the fake gateway records every path it served, and `/api/shutdown` is not
//!    among them;
//! 3. `wing start` refuses with a non-zero exit instead of printing
//!    `Gateway already running` (which left the home without a gateway);
//! 4. `wing reload` refuses without ever posting the reload;
//! 5. `wing status` says who owns the endpoint instead of calling it running,
//!    and keeps its exit code;
//! 6. the same home, a symlinked spelling of it, a relative `$WING_HOME` that
//!    names it, and an old gateway that reports no `home` all stay claimable —
//!    the last one with a warning that lands in the log file, never on stdout;
//! 7. a gateway whose health cannot be read is not shut down either: only
//!    "nothing is listening" means not-running.
//!
//! The fake gateway answers `/api/health` (plus `/api/shutdown`, recorded but
//! never expected) and nothing else.

use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

mod common;

use common::e2e::{RUN_TIMEOUT, read_request, run_wing, start_fake_gateway, wing_command};

/// How the fake gateway answers `/api/health`.
#[derive(Clone, Default)]
struct Health {
    /// The `home` it reports; `None` = an old gateway that sends no such field.
    home: Arc<Mutex<Option<String>>>,
    /// When set, `/api/health` fails (500) — a gateway this CLI cannot read.
    broken: Arc<AtomicBool>,
    /// When set, `/api/health` accepts the connection and never answers.
    hangs: Arc<AtomicBool>,
    /// The `service` the gateway answers `/api/health` with.
    service: Arc<Mutex<String>>,
    /// Every path the gateway served, in order.
    seen: Arc<Mutex<Vec<String>>>,
}

// ============================================================
// 假网关：最小 HTTP/1.1，只答 `/api/health`，记录每条请求路径
// ============================================================
async fn handle_conn(mut stream: TcpStream, health: Health) {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let Some((head, _body)) = read_request(&mut stream, &mut buf).await else {
            return;
        };
        let target = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("");
        let path = target.split('?').next().unwrap_or("");
        health.seen.lock().unwrap().push(path.to_owned());

        let (status, body) = match path {
            "/api/health" if health.hangs.load(Ordering::Relaxed) => {
                // Accept and never answer: the probe has to give up on its own.
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                return;
            }
            "/api/health" if health.broken.load(Ordering::Relaxed) => (
                "500 Internal Server Error",
                r#"{"error":"broken"}"#.to_string(),
            ),
            "/api/health" => {
                let mut answer = serde_json::json!({
                    "service": *health.service.lock().unwrap(),
                    "status": "ok",
                    "version": "test",
                    "uptime": 61,
                });
                if let Some(home) = health.home.lock().unwrap().clone() {
                    answer["home"] = serde_json::Value::String(home);
                }
                ("200 OK", answer.to_string())
            }
            "/api/shutdown" => ("200 OK", r#"{"ok":true}"#.to_string()),
            // Anything else is a test bug, not a case to answer with `{}`.
            _ => return,
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
            body.len(),
        );
        if stream.write_all(response.as_bytes()).await.is_err() {
            return;
        }
    }
}

struct Stub {
    /// The `WING_HOME` the CLI runs under (written into its `core/config.yaml`).
    home: PathBuf,
    port: u16,
    health: Health,
}

impl Stub {
    /// A fake gateway that starts out **silent** about its home (an old
    /// gateway); call [`Stub::reports_home`] to make it claim one.
    async fn start(tag: &str) -> Self {
        let health = Health::default();
        *health.service.lock().unwrap() = "wing-gateway".to_string();
        let (home, port) =
            start_fake_gateway("wing-identity-e2e", tag, health.clone(), handle_conn).await;
        Self { home, port, health }
    }

    /// What this gateway says its `WING_HOME` is.
    fn reports_home(&self, home: impl Into<String>) {
        *self.health.home.lock().unwrap() = Some(home.into());
    }

    /// Every path the fake gateway served, in order.
    fn requests(&self) -> Vec<String> {
        self.health.seen.lock().unwrap().clone()
    }

    fn shut_down(&self) -> bool {
        self.requests().iter().any(|path| path == "/api/shutdown")
    }
}

/// A wing home that is not the one the CLI runs under.
fn a_foreign_home() -> String {
    std::env::temp_dir()
        .join("wing-identity-e2e-foreign")
        .display()
        .to_string()
}

/// Run the real binary with a given cwd and `WING_HOME` (the shared helper always
/// passes an absolute home and inherits our cwd).
async fn run_wing_at(
    args: &[&str],
    home: &Path,
    cwd: &Path,
    wing_home: &str,
) -> (i32, String, String) {
    let mut command = wing_command(args, home);
    command.current_dir(cwd).env("WING_HOME", wing_home);
    let child = command.spawn().unwrap();
    let output = tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output())
        .await
        .unwrap_or_else(|_| panic!("`wing {args:?}` did not exit in {}s", RUN_TIMEOUT.as_secs()))
        .unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

// ============================================================
// Tests
// ============================================================

/// `wing ps` listed the **production** gateway's tasks from a CLI whose own home
/// was empty. It must now refuse and never ask for the session list.
#[tokio::test]
async fn ps_refuses_a_foreign_gateway_and_lists_nothing() {
    let foreign = a_foreign_home();
    let stub = Stub::start("ps").await;
    stub.reports_home(foreign.clone());

    let (code, stdout, stderr) = run_wing(&["ps"], &stub.home).await;

    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.is_empty(),
        "no table from a foreign gateway: {stdout}"
    );
    assert!(stderr.starts_with("wing ps error: "), "{stderr}");
    assert!(
        stderr.contains(&format!("127.0.0.1:{}", stub.port)),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("belongs to WING_HOME {foreign}")),
        "{stderr}"
    );
    assert!(
        stderr.contains(&stub.home.display().to_string()),
        "names this CLI's own home too: {stderr}"
    );
    assert_eq!(
        stub.requests(),
        ["/api/health"],
        "the foreign gateway was asked nothing but who it is"
    );
}

/// `wing stop` and `wing restart` both go through `stop_gateway_quiet`: neither
/// may post `/api/shutdown` to someone else's gateway.
#[tokio::test]
async fn stop_and_restart_never_shut_down_a_foreign_gateway() {
    let foreign = a_foreign_home();
    let stub = Stub::start("stop").await;
    stub.reports_home(foreign.clone());

    for (cmd, args) in [("stop", vec!["stop"]), ("restart", vec!["restart"])] {
        let (code, stdout, stderr) = run_wing(&args, &stub.home).await;

        assert_eq!(code, 1, "{cmd}: stdout: {stdout}\nstderr: {stderr}");
        assert!(stdout.is_empty(), "{cmd} printed: {stdout}");
        assert!(
            stderr.starts_with(&format!("wing {cmd} error: ")),
            "{stderr}"
        );
        assert!(stderr.contains("belongs to WING_HOME"), "{stderr}");
    }

    assert!(
        !stub.shut_down(),
        "shutdown was posted to a foreign gateway: {:?}",
        stub.requests()
    );
}

/// A gateway that cannot say who it is must not be shut down either: the probe
/// is fail-closed, and only "nothing is listening" means not-running.
#[tokio::test]
async fn stop_refuses_a_gateway_whose_health_cannot_be_read() {
    let stub = Stub::start("stop-broken").await;
    stub.health.broken.store(true, Ordering::Relaxed);

    let (code, stdout, stderr) = run_wing(&["stop"], &stub.home).await;

    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.starts_with("wing stop error: "), "{stderr}");
    assert!(stderr.contains("failed to verify the gateway"), "{stderr}");
    assert!(
        !stub.shut_down(),
        "shutdown was posted to a gateway nobody could identify: {:?}",
        stub.requests()
    );
}

/// A gateway that accepts the connection and never answers is not shut down
/// either — and the probe gives up on its own 2s budget, not the client's 60s.
#[tokio::test]
async fn stop_refuses_a_gateway_that_never_answers() {
    let stub = Stub::start("stop-hang").await;
    stub.health.hangs.store(true, Ordering::Relaxed);

    let started = std::time::Instant::now();
    let (code, stdout, stderr) = run_wing(&["stop"], &stub.home).await;

    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.starts_with("wing stop error: "), "{stderr}");
    assert!(
        stderr.contains("did not answer /api/health within 2s"),
        "{stderr}"
    );
    assert!(!stub.shut_down(), "{:?}", stub.requests());
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "the probe waited {:?} — the client's 60s timeout is not the budget here",
        started.elapsed()
    );
}

/// `wing config` is the other command that acts on whatever answers the
/// endpoint — and `settings/set` writes **that** gateway's `config.yaml`.
#[tokio::test]
async fn config_refuses_a_foreign_gateway() {
    let foreign = a_foreign_home();
    let stub = Stub::start("config").await;
    stub.reports_home(foreign.clone());

    let (code, stdout, stderr) = run_wing(&["config", "doctor"], &stub.home).await;

    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.starts_with("wing config error: "), "{stderr}");
    assert!(stderr.contains("belongs to WING_HOME"), "{stderr}");
    assert_eq!(
        stub.requests(),
        ["/api/health"],
        "no settings request was sent to a foreign gateway"
    );
}

/// `wing start` must not call someone else's gateway "already running": that
/// exit-0 answer is why the home's own gateway was never started.
#[tokio::test]
async fn start_refuses_a_foreign_gateway_instead_of_calling_it_running() {
    let foreign = a_foreign_home();
    let stub = Stub::start("start").await;
    stub.reports_home(foreign.clone());

    let (code, stdout, stderr) = run_wing(&["start"], &stub.home).await;

    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.starts_with("wing start error: "), "{stderr}");
    assert!(stderr.contains(&foreign), "{stderr}");
    assert!(
        !stderr.contains("Gateway already running"),
        "must not answer `already running`: {stderr}"
    );
    assert!(
        !stderr.contains("Gateway started"),
        "and no gateway of our own may be spawned on a taken port: {stderr}"
    );
}

/// `wing reload` asks who owns the gateway before it asks it to reload anything.
#[tokio::test]
async fn reload_refuses_a_foreign_gateway_and_reloads_nothing() {
    let foreign = a_foreign_home();
    let stub = Stub::start("reload").await;
    stub.reports_home(foreign.clone());

    let (code, stdout, stderr) = run_wing(&["reload"], &stub.home).await;

    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.starts_with("wing reload error: "), "{stderr}");
    assert!(stderr.contains("belongs to WING_HOME"), "{stderr}");
    assert!(
        stub.requests().iter().all(|path| path == "/api/health"),
        "the probe and `ensure_gateway` ask who it is; nothing else is sent: {:?}",
        stub.requests()
    );
}

/// `wing status` is a report: it keeps exit 0 and says who owns the endpoint
/// instead of claiming `Gateway is running`.
#[tokio::test]
async fn status_reports_the_owner_instead_of_running() {
    let foreign = a_foreign_home();
    let stub = Stub::start("status").await;
    stub.reports_home(foreign.clone());

    let (code, stdout, stderr) = run_wing(&["status"], &stub.home).await;

    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains(&format!(
            "Gateway on 127.0.0.1:{} belongs to another WING_HOME ({foreign})",
            stub.port
        )),
        "{stdout}"
    );
    assert!(
        !stdout.contains("Gateway is running"),
        "must not call it running: {stdout}"
    );
    assert!(
        stdout.contains(&stub.home.display().to_string()),
        "names this CLI's own home too: {stdout}"
    );
}

/// The ordinary case, unchanged: the gateway reports the very home this CLI
/// runs under → claimed as before.
#[tokio::test]
async fn a_matching_home_is_claimed_as_before() {
    let stub = Stub::start("match").await;
    stub.reports_home(stub.home.display().to_string());

    let (code, stdout, stderr) = run_wing(&["status"], &stub.home).await;
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("Gateway is running"), "{stdout}");

    let (code, stdout, stderr) = run_wing(&["start"], &stub.home).await;
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.contains("Gateway already running"), "{stderr}");
}

/// The gateway resolved its own path; the CLI read its `WING_HOME` from the
/// environment. The two spellings differ for the **same** directory — on macOS
/// `/var/…` vs `/private/var/…`, and in general through any symlink — and both
/// sides are canonicalized, so this must still be claimed.
///
/// The link is built here rather than borrowed from the platform's temp dir:
/// on Linux `/tmp` is a real directory, so "the canonical form of the scratch
/// home" would be the very same string and the case would test nothing.
#[cfg(unix)]
#[tokio::test]
async fn a_home_spelled_through_a_symlink_is_the_same_home() {
    let stub = Stub::start("alias").await;
    let link = stub.home.with_extension("link");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&stub.home, &link).unwrap();
    assert_ne!(link, stub.home);
    // The gateway resolves its path through the link; the CLI's `WING_HOME` is
    // the real directory.
    stub.reports_home(link.display().to_string());

    let (code, stdout, stderr) = run_wing(&["status"], &stub.home).await;

    let _ = std::fs::remove_file(&link);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("Gateway is running"), "{stdout}");
    assert!(!stdout.contains("belongs to another WING_HOME"), "{stdout}");
}

/// A gateway whose `/api/health` says it is something else is not shut down
/// either: `wing stop` only ever stops a `wing-gateway`.
#[tokio::test]
async fn stop_refuses_a_service_that_is_not_a_wing_gateway() {
    let stub = Stub::start("stop-other").await;
    *stub.health.service.lock().unwrap() = "other-service".to_string();

    let (code, stdout, stderr) = run_wing(&["stop"], &stub.home).await;

    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.starts_with("wing stop error: "), "{stderr}");
    assert!(
        stderr.contains("not wing-gateway") && stderr.contains("other-service"),
        "{stderr}"
    );
    assert!(!stub.shut_down(), "{:?}", stub.requests());
}

/// A relative `$WING_HOME` names a directory in **this CLI's** cwd, while the
/// gateway reports an absolute path (its own rule). The two must still meet:
/// the same directory is claimed, a same-named one under another cwd is not —
/// resolving the gateway's answer against our cwd is what made this a pair of
/// false claims before.
#[tokio::test]
async fn a_relative_wing_home_is_compared_against_our_own_cwd() {
    let stub = Stub::start("relative").await;
    let mine = common::e2e::scratch_home("wing-identity-e2e", "cwd-mine");
    let theirs = common::e2e::scratch_home("wing-identity-e2e", "cwd-theirs");
    let (mine_rel, theirs_rel) = (mine.join("rel"), theirs.join("rel"));
    // Both homes point at the one fake gateway: what differs is which directory
    // `./rel` names from this CLI's cwd, which is exactly what gets compared.
    for dir in [&mine_rel, &theirs_rel] {
        std::fs::create_dir_all(dir.join("core")).unwrap();
        std::fs::write(
            dir.join("core").join("config.yaml"),
            format!("gateway:\n  host: 127.0.0.1\n  port: {}\n", stub.port),
        )
        .unwrap();
    }

    // The gateway is the one under *our* cwd: `./rel` is the same directory.
    stub.reports_home(mine_rel.display().to_string());
    let (code, stdout, stderr) = run_wing_at(&["status"], &stub.home, &mine, "./rel").await;
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("Gateway is running"), "{stdout}");

    // Same `./rel`, a different cwd: the gateway reads another home.
    stub.reports_home(theirs_rel.display().to_string());
    let (code, stdout, stderr) = run_wing_at(&["status"], &stub.home, &mine, "./rel").await;
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("belongs to another WING_HOME"), "{stdout}");
}

/// An old gateway (no `home` field) cannot be judged: it is allowed, and the
/// warning goes to the log file — plus one `note:` line on stderr, `wing status`
/// being the report a user reads. stdout stays the report itself (machine
/// surfaces — `acp`, `--json` — never see either line).
#[tokio::test]
async fn an_old_gateway_without_home_is_allowed_with_a_logged_warning() {
    let stub = Stub::start("old").await;

    let (code, stdout, stderr) = run_wing(&["status"], &stub.home).await;

    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("Gateway is running"), "{stdout}");
    assert!(
        !stdout.contains("WING_HOME"),
        "stdout is the report: {stdout}"
    );
    assert!(
        stderr.contains("note: the gateway at")
            && stderr.contains("could not confirm its WING_HOME"),
        "status says out loud what it could not decide: {stderr}"
    );

    let logs = stub.home.join("tui").join("logs");
    let text: String = std::fs::read_dir(&logs)
        .unwrap_or_else(|e| panic!("no log dir at {}: {e}", logs.display()))
        .filter_map(|entry| std::fs::read_to_string(entry.ok()?.path()).ok())
        .collect();
    assert!(
        text.contains("cannot confirm its WING_HOME"),
        "the old-gateway warning is missing from the log: {text}"
    );
}
