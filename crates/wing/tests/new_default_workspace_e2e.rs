//! Exercise workspace selection through the CLI and record every loopback request.

use std::ffi::OsStr;
#[cfg(unix)]
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

const MODES: [(bool, bool); 4] = [(false, false), (false, true), (true, false), (true, true)];

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path = e2e::scratch_home("wing-new-workspace", name);
        #[cfg(unix)]
        let path = path.canonicalize().unwrap();
        Self(path)
    }

    fn directory(&self, name: impl AsRef<Path>) -> PathBuf {
        let path = self.0.join(name);
        std::fs::create_dir(&path).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn run(
    home: &Scratch,
    cwd: &Path,
    args: &[&str],
    workspace: Option<&OsStr>,
    remove_cwd: bool,
) -> (Output, Vec<(String, Value)>) {
    let cli_home = Scratch(home.directory("cli-home"));
    let home = &cli_home.0;
    std::fs::create_dir(home.join("core")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    std::fs::write(
        home.join("core/config.yaml"),
        format!("gateway:\n  host: 127.0.0.1\n  port: {port}\n"),
    )
    .unwrap();
    let mut command = e2e::wing_command(args, home);
    command
        .current_dir(cwd)
        .env_clear()
        .env("HOME", home)
        .env("WING_HOME", home)
        .env("TMPDIR", home)
        .env("WING_GATEWAY_CMD", home.join("no-gateway"));
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", std::path::absolute(profile).unwrap());
    }
    if let Some(path) = workspace {
        command.arg("--workspace").arg(path);
    }
    if remove_cwd {
        #[cfg(target_os = "linux")]
        {
            let path = std::ffi::CString::new(cwd.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: After chdir, the child only removes its own empty fixture using async-signal-safe rmdir.
            unsafe {
                command.pre_exec(move || {
                    if libc::rmdir(path.as_ptr()) == 0 {
                        Ok(())
                    } else {
                        Err(std::io::Error::last_os_error())
                    }
                });
            }
        }
        #[cfg(not(target_os = "linux"))]
        unreachable!("removed cwd requires Linux");
    }

    let child = command.spawn().expect("spawn wing new");
    let child = child.wait_with_output();
    tokio::pin!(child);
    let mut requests = Vec::new();
    let output = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            // Drain pending connections before collecting the child result.
            let mut stream = tokio::select! {
                biased;
                accepted = listener.accept() => accepted.unwrap().0,
                output = &mut child => break output.unwrap(),
            };
            let (head, raw_body) = e2e::read_request(&mut stream, &mut Vec::new())
                .await
                .expect("expected a complete HTTP request");
            let body: Value = if raw_body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&raw_body).unwrap()
            };
            let request = head.lines().next().unwrap();
            let response = match request {
                "GET /api/health HTTP/1.1" => {
                    json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1})
                }
                "POST /api/session/create HTTP/1.1" => json!({
                    "session_id": "s1", "template_name": "default", "backend": "file",
                    "workspace": body["workspace"], "title": body["title"],
                }),
                "POST /api/session/tag HTTP/1.1" => json!({
                    "ok": true, "session_id": "s1", "tags": ["demo"], "added": [], "removed": [],
                }),
                _ => panic!("unexpected request: {request}"),
            };
            requests.push((request.to_owned(), body));
            let response = response.to_string();
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            );
            stream.write_all(http.as_bytes()).await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("wing {args:?} timed out after requests: {requests:?}"));
    (output, requests)
}

fn new_args(metadata: bool, compact: bool) -> Vec<&'static str> {
    let mut args = vec!["new"];
    if metadata {
        args.extend(["--title", "sample", "--tag", "demo"]);
    }
    if compact {
        args.push("--json");
    }
    args
}

fn assert_success(
    (output, requests): (Output, Vec<(String, Value)>),
    workspace: &str,
    metadata: bool,
    compact: bool,
) {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let mut create = json!({"workspace": workspace});
    let mut expected_requests = vec![(String::from("GET /api/health HTTP/1.1"), Value::Null)];
    if metadata {
        create["tags"] = json!(["demo"]);
        create["title"] = json!("sample");
    }
    expected_requests.push((String::from("POST /api/session/create HTTP/1.1"), create));
    if metadata {
        expected_requests.push((
            String::from("POST /api/session/tag HTTP/1.1"),
            json!({"session_id": "s1"}),
        ));
    }
    assert_eq!(requests, expected_requests);

    let stdout = String::from_utf8(output.stdout).unwrap();
    if compact {
        let title = metadata.then_some("sample");
        let tags = if metadata { vec!["demo"] } else { vec![] };
        assert_eq!(
            serde_json::from_str::<Value>(&stdout).unwrap(),
            json!({
                "session_id": "s1", "parent_session_id": null, "title": title,
                "template_name": "default", "backend": "file", "tags": tags, "workspace": workspace,
            })
        );
    } else {
        let mut expected = String::from("session_id:  s1\n");
        if metadata {
            expected.push_str("title:       sample\n");
        }
        expected.push_str("template:    default\nbackend:     file\n");
        if metadata {
            expected.push_str("tags:        demo\n");
        }
        expected.push_str("workspace:   ");
        expected.push_str(workspace);
        expected.push('\n');
        assert_eq!(stdout, expected);
    }
}

#[cfg(unix)]
fn assert_rejected((output, requests): (Output, Vec<(String, Value)>), code: i32, reason: &str) {
    assert!(
        requests.is_empty(),
        "unexpected gateway traffic: {requests:?}"
    );
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(reason), "{stderr}");
    if code == 1 {
        assert!(stderr.starts_with("wing new error: "), "{stderr}");
        assert!(stderr.contains("Change to "), "{stderr}");
        assert!(stderr.contains("--workspace <PATH>"), "{stderr}");
        assert!(!stderr.contains('\u{fffd}'), "{stderr}");
    }
}

#[tokio::test]
async fn valid_defaults_and_explicit_paths_are_preserved() {
    let home = Scratch::new("valid");
    for name in ["proj-\u{fffd}", "项目 A"] {
        let cwd = home.directory(name);
        for (metadata, compact) in MODES {
            let args = new_args(metadata, compact);
            let result = run(&home, &cwd, &args, None, false).await;
            assert_success(result, cwd.to_str().unwrap(), metadata, compact);
        }
    }
    let args = new_args(true, true);
    let relative = " sub dir ";
    let result = run(&home, &home.0, &args, Some(relative.as_ref()), false).await;
    assert_success(result, relative, true, true);
}

#[cfg(unix)]
fn raw_path(bytes: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(bytes.to_vec())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn invalid_default_bytes_are_rejected_but_explicit_paths_work() {
    let home = Scratch::new("invalid-bytes");
    home.directory("proj-\u{fffd}");
    let absolute = home.directory("项目 A");
    let ff = home.directory(raw_path(b"proj-\xff"));
    let fe = home.directory(raw_path(b"proj-\xfe"));
    for cwd in [&ff, &fe] {
        for (metadata, compact) in MODES {
            let args = new_args(metadata, compact);
            let result = run(&home, cwd, &args, None, false).await;
            assert_rejected(
                result,
                1,
                "the current directory cannot be represented as UTF-8",
            );
        }
    }
    for (cwd, path) in [(&ff, absolute.as_os_str()), (&fe, OsStr::new(" sub dir "))] {
        for (metadata, compact) in MODES {
            let args = new_args(metadata, compact);
            let result = run(&home, cwd, &args, Some(path), false).await;
            assert_success(result, path.to_str().unwrap(), metadata, compact);
        }
    }

    let (output, requests) = run(&home, &ff, &["new", "--help"], None, false).await;
    assert!(requests.is_empty(), "{requests:?}");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("current directory must be readable and representable as UTF-8"),
        "{stdout}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn removed_default_directory_reports_io_error_but_explicit_path_works() {
    let home = Scratch::new("removed");
    let absolute = home.directory("项目 A");
    for workspace in [None, Some(absolute.as_os_str())] {
        for (metadata, compact) in MODES {
            let cwd = home.directory("removed");
            let args = new_args(metadata, compact);
            let result = run(&home, &cwd, &args, workspace, true).await;
            if let Some(path) = workspace {
                assert_success(result, path.to_str().unwrap(), metadata, compact);
            } else {
                let cause = std::io::Error::from_raw_os_error(libc::ENOENT);
                assert_rejected(
                    result,
                    1,
                    &format!("cannot read the current directory: {cause}"),
                );
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn invalid_explicit_argument_remains_a_usage_error() {
    let home = Scratch::new("invalid-argument");
    let workspace = raw_path(b"bad-\xff");
    for (metadata, compact) in MODES {
        let args = new_args(metadata, compact);
        let position = args.len() + 2;
        let result = run(&home, &home.0, &args, Some(&workspace), false).await;
        assert_rejected(
            result,
            2,
            &format!("argument #{position} is not valid UTF-8"),
        );
    }
}
