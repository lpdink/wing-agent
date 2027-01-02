//! Exercise the real start and auto-start paths with isolated gateway executables.

#![cfg(unix)]

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket};

const GATEWAY: &str = "wing-gateway";
const OVERRIDE_KEY: &str = "WING_GATEWAY_CMD";
const FIXTURE_LIFETIME: &str = "WING_TEST_SELECTION_LIFETIME";
const CASE_TIMEOUT: Duration = Duration::from_millis(6500);

#[derive(Clone, Copy, Debug)]
enum Entry {
    Start,
    Ps,
}

#[derive(Clone, Copy)]
enum CommandPath {
    Literal(&'static [u8]),
    Absolute(char),
    Unset,
}

#[derive(Clone, Copy)]
enum Search {
    Bin,
    Missing,
    ByteThenBin,
    CurrentThenBin,
}

#[derive(Clone, Copy, Debug)]
enum Expected {
    Started(char),
    Reused,
    BareName,
    EmptyPath,
    InvalidPath,
    Missing,
    Retried(char),
    Exited(char),
}

type Case = (&'static str, &'static str, CommandPath, Search, Expected);

#[rustfmt::skip]
fn cases() -> Vec<Case> {
    use CommandPath::{Absolute, Literal, Unset};
    use Expected::{BareName, EmptyPath, Exited, InvalidPath, Missing, Retried, Reused, Started};
    use Search::{Bin, ByteThenBin, CurrentThenBin};

    let replacement_files = if cfg!(target_os = "linux") {
        "BVXY"
    } else {
        "BVY"
    };
    let mut cases: Vec<Case> = vec![
        ("01-bare-both", "AB", Literal(b"wing-gateway"), Bin, BareName),
        ("02-bare-cwd", "A", Literal(b"wing-gateway"), Search::Missing, BareName),
        ("03-bare-path", "B", Literal(b"wing-gateway"), Bin, BareName),
        ("04-bare-empty-path-item", "ABV", Literal(b"wing-gateway"), CurrentThenBin, BareName),
        ("06-dot-relative", "ABV", Literal(b"./wing-gateway"), Bin, Started('A')),
        ("07-absolute-cwd", "ABV", Absolute('A'), Bin, Started('A')),
        ("08-absolute-path", "ABV", Absolute('B'), Bin, Started('B')),
        ("09-relative-space", "ABVS", Literal(b"sub dir/wing-gateway"), Bin, Started('S')),
        ("10-empty", "ABV", Literal(b""), Bin, EmptyPath),
        ("11-missing", "BV", Literal(b"./wing-gateway"), Bin, InvalidPath),
        ("12-not-executable", "ABVN", Absolute('N'), Bin, InvalidPath),
        ("15-replacement-character", replacement_files, Absolute('Y'), Bin, Started('Y')),
        ("16-venv-first", "ABV", Unset, Bin, Started('V')),
        ("17-path-fallback", "AB", Unset, Bin, Started('B')),
        ("20-empty-path-item", "AB", Unset, CurrentThenBin, Started('A')),
        ("21-healthy-with-bare-name", "ABV", Literal(b"wing-gateway"), Bin, Reused),
        ("symlink", "ABVL", Absolute('L'), Bin, Started('B')),
        ("directory", "ABVS", Literal(b"./sub dir"), Bin, InvalidPath),
        ("no-candidates", "", Unset, Bin, Missing),
        ("parent-relative", "ABV", Literal(b"../bin/wing-gateway"), Bin, Started('B')),
        ("bare-with-backslash", "KV", Literal(b"wing\\gateway"), Bin, BareName),
    ];
    if cfg!(target_os = "linux") {
        cases.extend([
            ("05-bare-bytes", "ZV", Literal(b"wing-\xff"), Bin, BareName),
            ("13-absolute-bytes", "BVXY", Absolute('X'), Bin, Started('X')),
            ("14-missing-bytes", "BVY", Absolute('X'), Bin, InvalidPath),
            ("18-byte-path-item", "ABXY", Unset, ByteThenBin, Started('X')),
            ("19-missing-byte-path-item", "ABY", Unset, ByteThenBin, Started('B')),
            ("22-healthy-with-missing-bytes", "BVY", Absolute('X'), Bin, Reused),
            ("dot-relative-bytes", "ZV", Literal(b"./wing-\xff"), Bin, Started('Z')),
            ("retry-75", "BVXY", Absolute('X'), Bin, Retried('X')),
            ("exit-2", "BVXY", Absolute('X'), Bin, Exited('X')),
        ]);
    }
    cases
}

struct Fixture {
    home: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let home = std::path::absolute(e2e::scratch_home("wing-gateway-selection", tag)).unwrap();
        fs::create_dir(home.join("home")).unwrap();
        fs::create_dir(home.join("work")).unwrap();
        Self { home }
    }

    fn candidate(&self, marker: char) -> PathBuf {
        let dir = match marker {
            'A' => "work",
            'B' => "bin",
            'V' => "venv/bin",
            'Y' => "custom-\u{fffd}",
            'S' => "work/sub dir",
            'N' => "notexec",
            'L' => "link",
            'X' => {
                return self
                    .home
                    .join(OsStr::from_bytes(b"custom-\xff"))
                    .join(GATEWAY);
            }
            'Z' => return self.home.join("work").join(OsStr::from_bytes(b"wing-\xff")),
            'K' => return self.home.join("work/wing\\gateway"),
            _ => unreachable!("unknown fixture candidate {marker}"),
        };
        self.home.join(dir).join(GATEWAY)
    }

    fn install(&self, marker: char, first_exit: Option<i32>) {
        let path = self.candidate(marker);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        if marker == 'L' {
            std::os::unix::fs::symlink(self.candidate('B'), path).unwrap();
            return;
        }
        let first_exit = first_exit.map_or_else(String::new, |code| {
            format!(
                "if [ ! -f \"$WING_HOME/first-attempt\" ]; then\n\
                 : > \"$WING_HOME/first-attempt\"\nexit {code}\nfi\n"
            )
        });
        fs::write(
            &path,
            format!(
                "#!/bin/sh\nprintf '%s %s %s %s %s\\n' '{marker}' \"$@\" >> \"$WING_HOME/attempts\"\n\
                 {first_exit}export WING_TEST_SELECTION_MARKER='{marker}'\n\
                 exec \"$WING_TEST_SELECTION_BIN\" --exact hold_gateway_fixture\n"
            ),
        )
        .unwrap();
        let mode = if marker == 'N' { 0o600 } else { 0o700 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn path(&self, search: Search) -> std::ffi::OsString {
        let bin = self.home.join("bin");
        let candidates = match search {
            Search::Bin => vec![bin],
            Search::Missing => vec![self.home.join("missing")],
            Search::ByteThenBin => vec![self.candidate('X').parent().unwrap().to_owned(), bin],
            Search::CurrentThenBin => vec![PathBuf::new(), bin],
        };
        std::env::join_paths(candidates).unwrap()
    }

    async fn invoke(
        &self,
        entry: Entry,
        path: CommandPath,
        search: Search,
        hot: bool,
    ) -> Observation {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = socket.local_addr().unwrap().port().to_string();
        fs::write(
            self.home.join("core/config.yaml"),
            format!("gateway:\n  host: 127.0.0.1\n  port: {port}\n"),
        )
        .unwrap();

        let lifetime = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let start = ["start", "--host", "127.0.0.1", "--port", &port];
        let args = match entry {
            Entry::Start => &start[..],
            Entry::Ps => &["ps", "--all", "--json"],
        };
        let mut command = e2e::wing_command(args, &self.home);
        command
            .env_clear()
            .current_dir(self.home.join("work"))
            .env("HOME", self.home.join("home"))
            .env("WING_HOME", &self.home)
            .env("PATH", self.path(search))
            .env("TOKIO_WORKER_THREADS", "2")
            .env(FIXTURE_LIFETIME, lifetime.local_addr().unwrap().to_string())
            .env("WING_TEST_SELECTION_BIN", std::env::current_exe().unwrap());
        // The CLI subprocess writes its own profile when CI instruments it.
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        match path {
            CommandPath::Unset => {}
            CommandPath::Literal(raw) => {
                command.env(OVERRIDE_KEY, OsStr::from_bytes(raw));
            }
            CommandPath::Absolute(marker) => {
                command.env(OVERRIDE_KEY, self.candidate(marker));
            }
        }

        let mut daemon = None;
        let mut requests = Vec::new();
        let (listener, unlistened) = if hot {
            (Some(socket.listen(16).unwrap()), None)
        } else {
            (None, Some(socket))
        };
        let output = {
            let serve = async {
                let (listener, marker) = if let Some(listener) = listener {
                    (listener, 'W')
                } else {
                    let (mut stream, _) = lifetime.accept().await.unwrap();
                    let marker = char::from(stream.read_u8().await.unwrap());
                    daemon = Some(stream);
                    (unlistened.unwrap().listen(16).unwrap(), marker)
                };
                serve_gateway(listener, marker, &mut requests).await;
            };
            tokio::select! {
                result = tokio::time::timeout(CASE_TIMEOUT, command.output()) => result,
                () = serve => panic!("fixture stopped before CLI exit"),
            }
        };
        // EOF releases the detached fixture. Wait for its end even when CLI times out.
        if let Some(mut daemon) = daemon {
            daemon.shutdown().await.unwrap();
            let mut remaining = Vec::new();
            tokio::time::timeout(Duration::from_secs(2), daemon.read_to_end(&mut remaining))
                .await
                .expect("detached fixture did not close its lifetime socket")
                .unwrap();
            assert!(remaining.is_empty());
        }

        Observation {
            output: output.expect("CLI exceeded the fixture timeout").unwrap(),
            attempts: read_attempts(&self.home.join("attempts")),
            requests,
            port,
            gateway_log: self.home.join("core/logs/gateway.log").exists(),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

fn read_attempts(path: &Path) -> String {
    match fs::read_to_string(path) {
        Ok(attempts) => attempts,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => panic!("cannot read process execution record: {error}"),
    }
}

async fn serve_gateway(listener: TcpListener, marker: char, requests: &mut Vec<String>) {
    loop {
        let (mut stream, _) = listener.accept().await.unwrap();
        let Some((head, _)) = e2e::read_request(&mut stream, &mut Vec::new()).await else {
            continue;
        };
        let request = head.lines().next().unwrap();
        let mut parts = request.split_whitespace();
        assert_eq!(parts.next(), Some("GET"), "{request}");
        let path = parts.next().unwrap().split('?').next().unwrap();
        requests.push(path.to_owned());
        let body = match path {
            "/api/health" => json!({
                "service": "wing-gateway", "status": "ok", "version": marker, "uptime": 1,
            }),
            "/api/session/list" => json!({"sessions": [{"id": marker, "status": "idle"}]}),
            _ => panic!("unexpected request: {request}"),
        };
        e2e::send_json(&mut stream, &body.to_string())
            .await
            .unwrap();
    }
}

#[test]
fn hold_gateway_fixture() {
    let Some(address) = std::env::var_os(FIXTURE_LIFETIME) else {
        return;
    };
    let marker = std::env::var("WING_TEST_SELECTION_MARKER").unwrap();
    let mut stream = std::net::TcpStream::connect(address.to_str().unwrap()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    stream.write_all(marker.as_bytes()).unwrap();
    assert_eq!(stream.read(&mut [0]).unwrap(), 0);
}

#[derive(Debug)]
struct Observation {
    output: Output,
    attempts: String,
    requests: Vec<String>,
    port: String,
    gateway_log: bool,
}

fn matches(entry: Entry, expected: Expected, observation: &Observation) -> bool {
    use Expected::{BareName, EmptyPath, Exited, InvalidPath, Missing, Retried, Reused, Started};
    let Observation {
        output,
        attempts,
        requests,
        port,
        gateway_log,
    } = observation;
    let attempt = |id| format!("{id} -H 127.0.0.1 -p {port}\n");
    let (executions, ready, code) = match expected {
        Started(id) => (attempt(id), Some(id), 0),
        Retried(id) => (attempt(id).repeat(2), Some(id), 0),
        Exited(id) => (attempt(id), None, 1),
        Reused => (String::new(), Some('W'), 0),
        BareName | EmptyPath | InvalidPath | Missing => (String::new(), None, 1),
    };
    let stdout = if let (Entry::Ps, Some(id)) = (entry, ready) {
        serde_json::from_slice::<Vec<Value>>(&output.stdout)
            .is_ok_and(|items| items.len() == 1 && items[0]["id"] == json!(id))
    } else {
        output.stdout.is_empty()
    };
    let lists = requests
        .iter()
        .filter(|path| *path == "/api/session/list")
        .count();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let diagnostic = match expected {
        BareName => {
            stderr.matches(OVERRIDE_KEY).count() == 1
                && stderr.contains("relative path such as ./wing-gateway")
                && stderr.contains("or an absolute path")
                && !stderr.contains("Failed to spawn gateway")
        }
        EmptyPath => stderr.contains("WING_GATEWAY_CMD is empty"),
        InvalidPath => stderr.contains(OVERRIDE_KEY) && stderr.contains("not an executable file"),
        Missing => stderr.contains("wing-gateway not found. Searched:"),
        Exited(_) => stderr.contains("Gateway exited immediately (exit status: 2)"),
        Reused if matches!(entry, Entry::Start) => stderr.contains("Gateway already running"),
        Started(_) | Retried(_) => stderr.contains("Gateway started (PID"),
        Reused => !stderr.contains(OVERRIDE_KEY),
    };
    output.status.code() == Some(code)
        && *attempts == executions
        && *gateway_log == !executions.is_empty()
        && stdout
        && lists == usize::from(matches!(entry, Entry::Ps) && ready.is_some())
        && (ready.is_none() || requests.iter().any(|path| path == "/api/health"))
        && diagnostic
}

async fn check_cases(entry: Entry) {
    let mut mismatches = Vec::new();
    for (tag, files, path, search, expected) in cases() {
        let fixture = Fixture::new(&format!("{entry:?}-{tag}"));
        for marker in files.chars() {
            let first_exit = match expected {
                Expected::Retried(id) if id == marker => Some(75),
                Expected::Exited(id) if id == marker => Some(2),
                _ => None,
            };
            fixture.install(marker, first_exit);
        }
        let observed = fixture
            .invoke(entry, path, search, matches!(expected, Expected::Reused))
            .await;
        if !matches(entry, expected, &observed) {
            mismatches.push(format!(
                "{tag}: expected {expected:?}, got status {:?}, attempts {:?}, requests {:?}, startup log {}, stdout {:?}, stderr {:?}",
                observed.output.status.code(), observed.attempts, observed.requests,
                observed.gateway_log, String::from_utf8_lossy(&observed.output.stdout),
                String::from_utf8_lossy(&observed.output.stderr),
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{entry:?} case mismatches:\n{}",
        mismatches.join("\n")
    );
}

#[tokio::test]
async fn start_selects_the_expected_gateway() {
    check_cases(Entry::Start).await;
}

#[tokio::test]
async fn ps_selects_the_expected_gateway() {
    check_cases(Entry::Ps).await;
}
