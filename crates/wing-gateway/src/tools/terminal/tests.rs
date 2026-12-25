use std::{path::PathBuf, sync::Arc, time::Duration};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::{Instant, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest, protocol::frame::coding::CloseCode},
};

use crate::{
    agent,
    boundary::{
        BackgroundService, CancellationToken, Document, ErrorKind, Result, Shutdown,
        agent::AgentDependencies,
        config::{
            AgentTemplate, ConfigSnapshot, ConfigSource, ModelBinding, Paths, ProviderConfig,
        },
        session::{SessionAccess, SessionDependencies},
    },
    platform::{self, AccessMode, AuthPolicy, RequestPolicy},
    provider, services, session, storage, tools,
};

use super::history::History;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
const WAIT: Duration = Duration::from_secs(5);
const PYTHON: &str = "/usr/bin/python3";

#[derive(Default)]
struct Settings(std::sync::RwLock<Document>);
struct Snapshot(Document);

impl ConfigSource for Settings {
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        Ok(Arc::new(Snapshot(self.0.read().unwrap().clone())))
    }
}
impl ConfigSnapshot for Snapshot {
    fn effective(&self) -> &Document {
        &self.0
    }
    fn model(&self, _: &str) -> Result<ModelBinding> {
        unreachable!("cold lookup must not bind a model")
    }
    fn provider(&self, _: &str) -> Result<Arc<ProviderConfig>> {
        unreachable!("no provider call in terminal tests")
    }
    fn template(&self, _: Option<&str>) -> Result<AgentTemplate> {
        unreachable!("cold lookup must not load a template")
    }
    fn expand_prompt(&self, _: &str, _: &str) -> Option<String> {
        unreachable!()
    }
}

struct Rig {
    directory: tempfile::TempDir,
    workspace: PathBuf,
    address: std::net::SocketAddr,
    http: reqwest::Client,
    stop: CancellationToken,
    server: JoinHandle<std::io::Result<()>>,
    store: storage::Storage,
    provider: Arc<dyn Shutdown>,
    sessions: Arc<session::Sessions>,
    tools: Arc<tools::Tools>,
    settings: Arc<Settings>,
    registry: Arc<platform::ws::Registry>,
}

impl Rig {
    async fn start(auth: bool) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let paths = Paths {
            core: directory.path().join("core"),
            sessions: directory.path().join("sessions"),
        };
        let stop = CancellationToken::new();
        let store = storage::open(paths, CancellationToken::new())
            .await
            .unwrap();
        let stored = store.file.claim("cold", &stop).await.unwrap();
        store
            .file
            .save_metadata(
                &stored,
                json!({"workspace":workspace}).as_object().unwrap().clone(),
                &stop,
            )
            .await
            .unwrap();
        let effective = json!({"gateway":{"auth":{"enabled":auth,"keys":[{"key":"term-admin"},{"key":"term-tool","role":"tool_runtime"}]},"remote_tool_timeout":0.2}}).as_object().unwrap().clone();
        let settings = Arc::new(Settings(std::sync::RwLock::new(effective.clone())));
        let tools = tools::new(settings.clone(), store.spills.clone()).unwrap();
        let provider = provider::new(settings.clone()).unwrap();
        let cache = provider::cache_ledger(store.db.clone());
        let agents = agent::new(AgentDependencies {
            config: settings.clone(),
            provider: provider.port,
            tools: tools.clone(),
            cache: cache.clone(),
            spills: store.spills.clone(),
        })
        .unwrap();
        let wake = services::new_wake(settings.clone(), store.db.clone()).unwrap();
        let sessions = session::new(SessionDependencies {
            file_store: store.file.clone(),
            memory_store: store.memory.clone(),
            config: settings.clone(),
            agents,
            memory: None,
            cache,
            wake,
        })
        .unwrap();
        let source = Arc::new(AuthPolicy::from_effective(&effective).unwrap());
        let policy = RequestPolicy::new(
            "127.0.0.1".into(),
            vec![],
            Arc::new(move || Ok(AccessMode::Operational(source.clone()))),
        );
        let lookup: Arc<dyn SessionAccess> = sessions.clone();
        let (main_ws, registry) = platform::ws::new(platform::ws::Dependencies {
            authenticate: policy.ws_authorizer(),
            sessions: Some(sessions.clone()),
            tool_hosts: Some(tools.clone()),
        });
        let router = platform::app_router(
            policy,
            stop.clone(),
            vec![tools::routes(tools.clone(), lookup), main_ws],
        );
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(platform::serve(listener, router, stop.clone()));
        let http = reqwest::Client::builder().timeout(WAIT).build().unwrap();
        Self {
            directory,
            workspace,
            address,
            http,
            stop,
            server,
            store,
            provider: provider.shutdown,
            sessions,
            tools,
            settings,
            registry,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }
    fn socket(&self, path: &str) -> String {
        format!("ws://{}{path}", self.address)
    }
    async fn request(&self, path: &str, body: Option<Value>) -> (u16, Value) {
        let request = match body {
            Some(body) => self.http.post(self.url(path)).json(&body),
            None => self.http.get(self.url(path)),
        };
        let response = request.bearer_auth("term-admin").send().await.unwrap();
        (response.status().as_u16(), response.json().await.unwrap())
    }
    async fn create(&self) -> Value {
        let (status, value) = self
            .request(
                "/api/terminal/create",
                Some(json!({"cols":80,"rows":24,"shell":"/bin/sh","session_id":"cold"})),
            )
            .await;
        assert_eq!(status, 200, "{value}");
        value["terminal"].clone()
    }
    async fn open(
        &self,
        id: &str,
        cols: &str,
        rows: &str,
        key: Option<&str>,
        origin: Option<&str>,
    ) -> std::result::Result<Socket, tokio_tungstenite::tungstenite::Error> {
        let mut request = self
            .socket(&format!("/ws/term?id={id}&cols={cols}&rows={rows}"))
            .into_client_request()
            .unwrap();
        if let Some(key) = key {
            request
                .headers_mut()
                .insert("authorization", format!("Bearer {key}").parse().unwrap());
        }
        if let Some(origin) = origin {
            request
                .headers_mut()
                .insert("origin", origin.parse().unwrap());
        }
        connect_async(request).await.map(|(ws, _)| ws)
    }
    async fn close(&self, id: &str) -> Value {
        let (status, value) = self
            .request("/api/terminal/close", Some(json!({"id":id})))
            .await;
        assert_eq!(status, 200, "{value}");
        value
    }
    async fn finish(self) {
        self.finish_with_result().await.unwrap();
    }

    async fn finish_with_result(self) -> Result<()> {
        self.stop.cancel();
        timeout(WAIT, self.server).await.unwrap().unwrap().unwrap();
        self.registry.shutdown().await.unwrap();
        self.sessions.shutdown().await.unwrap();
        let result = self.tools.shutdown().await;
        self.provider.shutdown().await.unwrap();
        self.store.shutdown.shutdown().await.unwrap();
        drop(self.directory);
        result
    }
}

async fn message(ws: &mut Socket) -> Message {
    timeout(WAIT, ws.next())
        .await
        .expect("no socket message")
        .unwrap()
        .unwrap()
}
async fn attached(ws: &mut Socket) -> (Value, Bytes) {
    let frame: Value = serde_json::from_str(message(ws).await.to_text().unwrap()).unwrap();
    let Message::Binary(replay) = message(ws).await else {
        panic!("no replay")
    };
    assert!(replay.starts_with(b"\x1b[0m\x1b[2J\x1b[H"));
    (frame, replay)
}
async fn shell(ws: &mut Socket, command: impl Into<Bytes>) {
    ws.send(Message::Binary(command.into())).await.unwrap();
}
async fn read_until(ws: &mut Socket, needle: &[u8]) -> Vec<u8> {
    timeout(WAIT, async {
        let mut output = Vec::new();
        loop {
            let frame = message(ws).await;
            let Message::Binary(bytes) = frame else {
                panic!(
                    "expected terminal bytes after {} bytes, got {frame:?}",
                    output.len()
                )
            };
            let start = output.len().saturating_sub(needle.len().saturating_sub(1));
            output.extend_from_slice(&bytes);
            if memchr::memmem::find(&output[start..], needle).is_some() {
                return output;
            }
        }
    })
    .await
    .expect("terminal output marker absent")
}
fn id(info: &Value) -> &str {
    info["id"].as_str().unwrap()
}
async fn closed(ws: &mut Socket, expected: u16, reason: &str) {
    loop {
        let frame = timeout(Duration::from_secs(15), ws.next())
            .await
            .expect("original viewer close deadline exceeded")
            .unwrap()
            .unwrap();
        if let Message::Close(Some(close)) = frame {
            assert_eq!(close.code, CloseCode::from(expected));
            assert_eq!(close.reason.as_str(), reason);
            return;
        }
    }
}

#[tokio::test]
async fn authenticates_before_managed_upgrade_and_validates_http_and_viewer_controls() {
    let rig = Rig::start(true).await;
    for (body, status, detail) in [
        (json!({}), 400, "cols and rows"),
        (json!({"cols":true,"rows":24}), 400, "cols and rows"),
        (json!({"cols":80,"rows":501}), 400, "cols and rows"),
        (
            json!({"cols":80,"rows":24,"cwd":""}),
            400,
            "cwd must be a directory",
        ),
        (
            json!({"cols":80,"rows":24,"cwd":"/wing-test-missing-dir"}),
            400,
            "not a directory",
        ),
        (
            json!({"cols":80,"rows":24,"session_id":"unknown"}),
            404,
            "session not found",
        ),
        (
            json!({"cols":80,"rows":24,"session_id":"../unknown"}),
            400,
            "invalid session_id",
        ),
        (
            json!({"cols":80,"rows":24,"shell":"/wing-test-missing-shell"}),
            400,
            "[Errno 2]",
        ),
        (json!({"cols":80,"rows":24,"shell":5}), 422, "valid string"),
    ] {
        let (actual, value) = rig.request("/api/terminal/create", Some(body)).await;
        assert_eq!(actual, status, "{value}");
        assert!(value["detail"].as_str().unwrap().contains(detail));
    }
    assert_eq!(
        rig.request("/api/terminal/close", Some(json!({"id":"wrong"})))
            .await
            .0,
        400
    );
    assert_eq!(
        rig.request("/api/terminal/close", Some(json!({}))).await.0,
        422
    );
    for key in [None, Some("term-tool")] {
        let mut request = rig.http.get(rig.url("/api/terminal/list"));
        if let Some(key) = key {
            request = request.bearer_auth(key);
        }
        assert!(matches!(
            request.send().await.unwrap().status().as_u16(),
            401 | 403
        ));
    }
    for (endpoint, body, mime, expected) in [
        ("create", "", "application/json", 400),
        ("close", "", "application/json", 422),
        ("create", "{", "application/json", 422),
        ("create", "{}", "text/plain", 422),
    ] {
        let response = rig
            .http
            .post(rig.url(&format!("/api/terminal/{endpoint}")))
            .bearer_auth("term-admin")
            .header("content-type", mime)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), expected);
    }
    let terminal = rig.create().await;
    assert_eq!(terminal["cwd"], rig.workspace.to_str().unwrap());
    let tid = id(&terminal);
    for (key, origin) in [
        (None, None),
        (Some("term-tool"), None),
        (Some("term-admin"), Some("https://foreign.example")),
    ] {
        assert!(
            matches!(rig.open(tid,"80","24",key,origin).await,Err(tokio_tungstenite::tungstenite::Error::Http(response)) if response.status()==403)
        );
    }
    let mut missing = rig
        .open("t-00000000", "80", "24", Some("term-admin"), None)
        .await
        .unwrap();
    closed(&mut missing, 4004, "terminal not found").await;
    let mut invalid = rig
        .open(tid, "abc", "24", Some("term-admin"), None)
        .await
        .unwrap();
    closed(&mut invalid, 4008, "invalid terminal size").await;
    let mut ws = rig
        .open(tid, "80", "24", Some("term-admin"), None)
        .await
        .unwrap();
    assert_eq!(attached(&mut ws).await.0["id"], tid);
    ws.send(Message::Text(
        r#"{"type":"resize","cols":true,"rows":24}"#.into(),
    ))
    .await
    .unwrap();
    closed(&mut ws, 4008, "invalid terminal size").await;
    assert_eq!(
        rig.request("/api/terminal/list", None).await.1,
        json!({"terminals":[terminal]})
    );
    assert_eq!(rig.close(tid).await, json!({"ok":true,"closed":true}));
    assert_eq!(rig.close(tid).await, json!({"ok":true,"closed":false}));
    rig.finish().await;
}

#[tokio::test]
async fn terminal_json_checks_known_types_without_building_deep_unknown_values() {
    let rig = Rig::start(false).await;
    let deep = format!("{}0{}", "[".repeat(4096), "]".repeat(4096));
    let payload = format!(r#"{{"cols":80,"rows":24,"shell":"/bin/sh","extra":{deep}}}"#);
    let result = rig
        .http
        .post(rig.url("/api/terminal/create"))
        .header("content-type", "application/json")
        .body(payload)
        .send()
        .await
        .unwrap();
    assert_eq!(result.status().as_u16(), 200);
    let value: Value = result.json().await.unwrap();
    let tid = id(&value["terminal"]);
    let mut ws = rig.open(tid, "80", "24", None, None).await.unwrap();
    attached(&mut ws).await;
    let resize = format!(r#"{{"type":"resize","cols":101,"rows":37,"extra":{deep}}}"#);
    ws.send(Message::Text(resize.into())).await.unwrap();
    shell(&mut ws, "stty size; printf 'resize-%s\\n' complete\r").await;
    let screen = read_until(&mut ws, b"resize-complete\r\n").await;
    assert!(memchr::memmem::find(&screen, b"37 101\r\n").is_some());
    let invalid = format!(r#"{{"type":"resize","cols":{deep},"rows":37}}"#);
    ws.send(Message::Text(invalid.into())).await.unwrap();
    closed(&mut ws, 4008, "invalid terminal size").await;
    let _ = ws.flush().await;
    assert_eq!(rig.close(tid).await, json!({"ok":true,"closed":true}));
    rig.finish().await;
}

#[tokio::test]
async fn replacement_and_exit_replay_are_repeatable_on_real_sockets() {
    let rig = Rig::start(false).await;
    std::fs::write(rig.workspace.join("emit.sh"), "printf 'old-history\\n'\ni=0\nwhile [ \"$i\" -lt 5100 ]; do printf 'history-line-%04d\\n' \"$i\"; i=$((i+1)); done\nprintf 'session=%s\\n' \"$WING_SESSION_ID\"\n").unwrap();
    for _ in 0..10 {
        timeout(Duration::from_secs(15),async {
            let terminal = rig.create().await;
            let tid = id(&terminal);
            let mut first = rig.open(tid,"80","24",None,None).await.unwrap();
            assert_eq!(attached(&mut first).await.0["replayed"],false);
            shell(&mut first, "sh ./emit.sh\r").await;
            let seen = read_until(&mut first,b"session=cold\r\n").await;
            assert!(memchr::memmem::find(&seen,b"old-history\r\n").is_some());
            let mut second = rig.open(tid,"101","37",None,None).await.unwrap();
            let (frame,replay) = attached(&mut second).await;
            assert_eq!(frame, json!({"type":"attached","id":tid,"cols":101,"rows":37,"pid":terminal["pid"],"replayed":true}));
            assert_eq!(memchr::memmem::find_iter(&replay,b"old-history\r\n").count(),0);
            let count = memchr::memmem::find_iter(&replay,b"history-line-").count();
            assert!((4995..=4999).contains(&count),"{count}");
            assert!(memchr::memmem::find(&replay,b"history-line-5098\r\nhistory-line-5099\r\nsession=cold\r\n").is_some());
            closed(&mut first,4009,"superseded").await;
            second.send(Message::Text("not JSON".into())).await.unwrap();
            second.send(Message::Text(r#"{"type":"unrecognized"}"#.into())).await.unwrap();
            shell(&mut second,"exit 7\r").await;
            expect_exit(&mut second).await;
            let mut reattached = take_after_exit(&rig, tid).await;
            expect_exit(&mut reattached).await;
            let (_, listed) = rig.request("/api/terminal/list",None).await;
            assert_eq!(listed["terminals"][0]["alive"],false);
            assert_eq!(listed["terminals"][0]["exit"]["code"],7);
            rig.close(tid).await;
        }).await.expect("15-second BASE replacement contract");
    }
    rig.finish().await;
}

async fn expect_exit(socket: &mut Socket) {
    loop {
        if let Message::Text(exit) = message(socket).await {
            assert_eq!(
                serde_json::from_str::<Value>(&exit).unwrap(),
                json!({"type":"exit","code":7,"signal":null})
            );
            return;
        }
    }
}

async fn take_after_exit(rig: &Rig, tid: &str) -> Socket {
    loop {
        let (_, listed) = rig.request("/api/terminal/list", None).await;
        if !listed["terminals"][0]["alive"].as_bool().unwrap() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut viewer = rig.open(tid, "80", "24", None, None).await.unwrap();
    assert_eq!(attached(&mut viewer).await.0["id"], tid);
    viewer
}

#[tokio::test]
async fn pty_preserves_binary_frames_resize_and_explicit_close_reaps_job_groups() {
    let rig = Rig::start(false).await;
    let data = Bytes::from((0..128 * 1024).map(|i| i as u8).collect::<Vec<_>>());
    let mut digest = String::new();
    for byte in Sha256::digest(&data) {
        std::fmt::Write::write_fmt(&mut digest, format_args!("{byte:02x}")).unwrap();
    }
    std::fs::write(rig.workspace.join("digest.py"), "import hashlib, os, termios, tty\nsaved = termios.tcgetattr(0)\ntry:\n tty.setraw(0)\n os.write(1,b'ready for input\\n')\n buf=bytearray()\n while len(buf)<131072: buf.extend(os.read(0,131072-len(buf)))\nfinally: termios.tcsetattr(0,termios.TCSADRAIN,saved)\nprint(hashlib.sha256(buf).hexdigest(),flush=True)\n").unwrap();
    let terminal = rig.create().await;
    let mut ws = rig
        .open(
            id(&terminal),
            "80",
            "24",
            None,
            Some("http://127.0.0.1:5199"),
        )
        .await
        .unwrap();
    attached(&mut ws).await;
    ws.send(Message::Text(
        r#"{"type":"resize","cols":98,"rows":33}"#.into(),
    ))
    .await
    .unwrap();
    shell(&mut ws, format!("stty size; {} ./digest.py\r", PYTHON)).await;
    let ready = read_until(&mut ws, b"ready for input\n").await;
    assert!(memchr::memmem::find(&ready, b"33 98\r\n").is_some());
    shell(&mut ws, data).await;
    read_until(&mut ws, format!("{digest}\r\n").as_bytes()).await;
    shell(&mut ws,"trap '' HUP TERM; nohup sh -c 'echo \"$$\" > background.pid; exec sleep 30' </dev/null >/dev/null 2>&1 &\r").await;
    let pid = find_pid(rig.workspace.join("background.pid")).await;
    assert_ne!(
        unsafe { libc::getpgid(pid) },
        terminal["pid"].as_i64().unwrap() as i32
    );
    assert_eq!(
        rig.close(id(&terminal)).await,
        json!({"ok":true,"closed":true})
    );
    closed(&mut ws, 1000, "terminal closed").await;
    assert!(
        !live_pid(pid),
        "close acknowledged before the background job stopped"
    );
    assert!(!live_pid(terminal["pid"].as_i64().unwrap() as i32));
    rig.finish().await;
}

async fn find_pid(path: PathBuf) -> i32 {
    timeout(WAIT, async {
        loop {
            if let Ok(text) = tokio::fs::read_to_string(&path).await
                && let Ok(pid) = text.trim().parse()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[cfg(target_os = "linux")]
fn live_pid(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|line| {
            line.rsplit_once(") ")
                .map(|(_, tail)| !tail.starts_with('Z'))
        })
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn live_pid(pid: i32) -> bool {
    let output = std::process::Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&output.stdout);
    output.status.success() && !state.trim().is_empty() && !state.trim_start().starts_with('Z')
}

#[tokio::test]
async fn terminal_reap_reclaims_capacity_and_exempts_attached_viewer() {
    let logs = tracing_subscriber::fmt().with_test_writer().finish();
    let _logs = tracing::subscriber::set_default(logs);
    let rig = Rig::start(false).await;
    let mut terms = Vec::new();
    for _ in 0..8 {
        terms.push(rig.create().await);
    }
    let (status, error) = rig
        .request(
            "/api/terminal/create",
            Some(json!({"cols":80,"rows":24,"shell":"/bin/sh"})),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(error["detail"], "terminal limit reached");
    let pid = terms[0]["pid"].as_i64().unwrap() as i32;
    assert_eq!(unsafe { libc::kill(-pid, libc::SIGKILL) }, 0);
    timeout(WAIT, async {
        loop {
            if rig.request("/api/terminal/list", None).await.1["terminals"][0]["alive"] == false {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let new = rig.create().await;
    let mut viewer = rig.open(id(&new), "80", "24", None, None).await.unwrap();
    attached(&mut viewer).await;
    let terminals = rig.tools.terminals();
    assert_eq!(terminals.count(), 8);
    assert_eq!(terminals.slots_in_use(), 8);
    assert_eq!(terminals.reaped().exited, 1);
    let future = Instant::now() + Duration::from_secs(1801);
    assert_eq!(terminals.reap_at(future).await.len(), 7);
    assert_eq!(terminals.reaped().idle, 7);
    assert_eq!(terminals.count(), 1);
    assert_eq!(
        rig.request("/api/terminal/list", None).await.1["terminals"][0]["id"],
        new["id"]
    );
    let stop = CancellationToken::new();
    let mut observed = Box::pin(terminals.run(stop.clone()));
    assert!(futures_util::poll!(&mut observed).is_pending());
    stop.cancel();
    timeout(Duration::from_millis(100), observed)
        .await
        .unwrap()
        .unwrap();
    rig.finish().await;
    assert_eq!(terminals.count(), 0);
}

#[test]
fn terminal_history_limits_raw_bytes_and_normalizes_truncated_prefix() {
    let mut h = History::default();
    h.append(Bytes::new());
    assert_eq!(
        h.snapshot().into_bytes(),
        b"\x1b[0m\x1b[2J\x1b[H".as_slice()
    );
    let mut data = vec![b'x'; 8 * 1024 * 1024 + 1];
    data[0] = 0xc3;
    data[1] = 0xa9;
    h.append(Bytes::from(data));
    let replay = h.snapshot();
    assert!(replay.truncated);
    assert!(replay.into_bytes().ends_with(b"xxx"));
    let mut h = History::default();
    h.append(Bytes::from(vec![b'a'; 8 * 1024 * 1024]));
    h.append(Bytes::from_static(b"\nlast\n"));
    let replay = h.snapshot().into_bytes();
    assert!(replay.ends_with(b"last\n"));
    assert!(replay.len() < 256);
}

#[tokio::test]
async fn real_main_ws_writer_reports_calls_timeout_reload_and_host_disconnect() {
    use crate::boundary::tools::ToolExecutor;
    let rig = Rig::start(true).await;
    let mut request = rig
        .socket("/ws?client_id=real.host")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("authorization", "Bearer term-tool".parse().unwrap());
    let (mut ws, _) = connect_async(request).await.unwrap();
    let hello: Value = serde_json::from_str(message(&mut ws).await.to_text().unwrap()).unwrap();
    assert_eq!(hello["type"], "connected");
    assert_eq!(rig.tools.remote_tool_host_count(), 1);
    let register = |tools: Value| {
        rig.http
            .post(rig.url("/api/tools/register"))
            .bearer_auth("term-tool")
            .header("X-Client-Id", "real.host")
            .json(&json!({"tools":tools}))
    };
    let invalid = register(
        json!([{"name":"x.y","description":42,"params":[{"name":1,"type":"bad"}]},{"name":""}]),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(invalid.status(), 422);
    assert_eq!(
        invalid.json::<Value>().await.unwrap()["detail"],
        concat!(
            "Value error, tool name must not contain '.'; Input should be a valid string; ",
            "Input should be a valid string; Input should be 'string', 'integer', 'number', 'boolean', 'array' or 'object'; ",
            "Value error, tool name must not be empty"
        )
    );
    for (value, detail) in [
        (json!([]), "Input should be a valid boolean"),
        (json!(0.5), "Input should be a valid boolean"),
        (
            json!(7),
            "Input should be a valid boolean, unable to interpret input",
        ),
    ] {
        let invalid = register(
            json!([{"name":"Echo","params":[{"name":"arg","type":"boolean","required":value}]}]),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(invalid.json::<Value>().await.unwrap()["detail"], detail);
    }
    let response = register(json!([{"name":"Echo","llm_name":"EchoFromSdk"}]))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"ok":true,"registered":["real.host.Echo"]})
    );
    let tools = rig.tools.clone();
    let invoke = move || {
        let tools = tools.clone();
        tokio::spawn(async move {
            let call = crate::tools::tests::bound_request(
                &tools,
                "real.host.Echo",
                json!({"text":"payload"}),
            );
            tools.execute(call, CancellationToken::new()).await.unwrap()
        })
    };
    rig.settings.0.write().unwrap()["gateway"]["remote_tool_timeout"] = json!(0);
    let timed = invoke().await.unwrap();
    assert!(!timed.success && timed.content.contains("timed out"));
    assert!(timeout(Duration::from_millis(50), ws.next()).await.is_err());

    rig.settings.0.write().unwrap()["gateway"]["remote_tool_timeout"] = json!(30);
    let task = invoke();
    let call: Value = serde_json::from_str(message(&mut ws).await.to_text().unwrap()).unwrap();
    assert_eq!(call["type"], "tool_call_request");
    assert_eq!(call["name"], "Echo");
    assert_eq!(call["arguments"], json!({"text":"payload"}));
    ws.send(Message::Text(
        json!({"type":"tool_call_result","call_id":call["call_id"],"result":"real ack"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let result = timeout(WAIT, task).await.unwrap().unwrap();
    assert!(result.success);
    assert_eq!(result.content, "real ack");
    let task = invoke();
    assert!(matches!(message(&mut ws).await, Message::Text(_)));
    ws.close(None).await.unwrap();
    let result = timeout(WAIT, task).await.unwrap().unwrap();
    assert!(!result.success && result.content.contains("aborted"));
    assert_eq!(rig.tools.remote_tool_host_count(), 0);
    assert!(rig.tools.resolve("real.host.Echo").is_err());
    rig.finish().await;
}

#[tokio::test]
async fn live_storage_cold_media_files_and_workspace_headers() {
    let rig = Rig::start(true).await;
    for (body, name) in [
        ("first", "report.txt"),
        ("first", "report.txt"),
        ("other", "report-2.txt"),
    ] {
        let resp = rig
            .http
            .post(rig.url("/api/session/files?session_id=cold&name=report.txt"))
            .bearer_auth("term-admin")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let value: Value = resp.json().await.unwrap();
        assert_eq!(value["file"]["name"], name);
        assert_eq!(
            tokio::fs::read(value["file"]["path"].as_str().unwrap())
                .await
                .unwrap(),
            body.as_bytes()
        );
    }
    let gif = Bytes::from_static(b"GIF89a\x02\x00\x03\x00");
    let resp = rig
        .http
        .post(rig.url("/api/session/media?session_id=cold&name=sample.gif"))
        .bearer_auth("term-admin")
        .body(gif.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let value: Value = resp.json().await.unwrap();
    assert_eq!(value["media"]["width"], 2);
    assert_eq!(value["media"]["height"], 3);
    assert_eq!(
        rig.tools.media_upload_counts(),
        tools::MediaUploadCounts {
            uploads: 1,
            bytes: gif.len() as u64
        }
    );
    let reference = value["media"]["id"].as_str().unwrap();
    let read =
        format!("/api/session/media?session_id=cold&media_id={reference}&api_key=term-admin");
    let response = rig.http.get(rig.url(&read)).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "image/gif");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert_eq!(response.bytes().await.unwrap(), gif);
    assert_eq!(
        rig.http
            .post(rig.url(&read))
            .body("bad")
            .send()
            .await
            .unwrap()
            .status(),
        400
    ); // query key authenticates this path in BASE.
    assert_eq!(rig.tools.media_upload_counts().uploads, 1);
    let html = rig.workspace.join("test.html");
    tokio::fs::write(&html, b"<b>hello</b>").await.unwrap();
    let query: String = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("path", html.to_str().unwrap())
        .append_pair("api_key", "term-admin")
        .finish();
    let response = rig
        .http
        .get(rig.url(&format!("/api/workspace/read?{query}")))
        .header("Range", "bytes=3-7")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 206);
    assert_eq!(response.headers()["content-security-policy"], "sandbox");
    assert_eq!(
        response.headers()["content-type"],
        "text/html; charset=utf-8"
    );
    assert_eq!(response.bytes().await.unwrap(), "hello");
    rig.finish().await;
}

#[tokio::test]
async fn paused_viewer_keeps_full_ordered_output_and_other_terminal_progresses() {
    let rig = Rig::start(false).await;
    let terminal = rig.create().await;
    let mut slow = rig
        .open(id(&terminal), "80", "24", None, None)
        .await
        .unwrap();
    attached(&mut slow).await;
    shell(&mut slow, "stty -echo; printf 'stream-%s\\n' start\r").await;
    read_until(&mut slow, b"stream-start\r\n").await;
    shell(
        &mut slow,
        "head -c 12582912 /dev/zero; printf '\\nstream-%s\\n' done; printf ok > drained.txt; exit 7\r",
    )
    .await;

    let other = rig.create().await;
    let mut healthy = rig.open(id(&other), "80", "24", None, None).await.unwrap();
    attached(&mut healthy).await;
    shell(&mut healthy, "printf 'other-%s\\n' verified\r").await;
    read_until(&mut healthy, b"other-verified\r\n").await;
    assert!(!rig.workspace.join("drained.txt").exists());

    let seen = read_until(&mut slow, b"stream-done\r\n").await;
    assert_eq!(
        seen.iter().filter(|&&byte| byte == 0).count(),
        12 * 1024 * 1024
    );
    expect_exit(&mut slow).await;
    assert_eq!(
        std::fs::read(rig.workspace.join("drained.txt")).unwrap(),
        b"ok"
    );
    let mut replacement = rig
        .open(id(&terminal), "80", "24", None, None)
        .await
        .unwrap();
    let (info, replay) = attached(&mut replacement).await;
    assert_eq!(info["replayed"], true);
    assert!(memchr::memmem::find(&replay, b"stream-done\r\n").is_some());
    expect_exit(&mut replacement).await;
    rig.finish().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn gateway_shutdown_hangs_up_the_shell_and_preserves_independent_jobs() {
    let rig = Rig::start(false).await;
    let terminal = rig.create().await;
    let sid = terminal["pid"].as_i64().unwrap() as i32;
    let mut ws = rig
        .open(id(&terminal), "80", "24", None, None)
        .await
        .unwrap();
    attached(&mut ws).await;
    shell(&mut ws,"trap '' HUP TERM; nohup sh -c 'echo \"$$\" > shutdown-job.pid; exec sleep 30' </dev/null >/dev/null 2>&1 &\r").await;
    let pid = find_pid(rig.workspace.join("shutdown-job.pid")).await;
    struct Cleanup {
        pid: i32,
        sid: i32,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if unsafe { libc::getsid(self.pid) } == self.sid {
                unsafe {
                    libc::kill(self.pid, libc::SIGKILL);
                }
            }
        }
    }
    let _cleanup = Cleanup { pid, sid };
    assert_ne!(unsafe { libc::getpgid(pid) }, sid);
    rig.finish().await;
    assert!(!live_pid(sid));
    assert!(live_pid(pid));
}

#[tokio::test]
async fn terminal_formats_match_observed_python_base() {
    let cases: Value = serde_json::from_slice(include_bytes!("base-wire.json")).unwrap();
    let rig = Rig::start(false).await;
    let terminal = rig.create().await;
    let mut expected = cases["created"]["body"]["terminal"].clone();
    for field in ["id", "pid", "cwd", "created_at"] {
        expected[field] = terminal[field].clone();
    }
    assert_eq!(terminal, expected);
    let mut ws = rig
        .open(id(&terminal), "80", "24", None, None)
        .await
        .unwrap();
    let (actual, replay) = attached(&mut ws).await;
    let mut expected = cases["attached"].clone();
    expected["id"] = terminal["id"].clone();
    expected["pid"] = terminal["pid"].clone();
    assert_eq!(actual, expected);
    let prefix = cases["replay_prefix"].as_str().unwrap();
    let actual = replay[..prefix.len() / 2]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    // Prompts are process/host dependent after the fixed nine-byte reset prefix.
    assert_eq!(&actual[..18], &prefix[..18]);
    shell(&mut ws, "exit 7\r").await;
    loop {
        if let Message::Text(exit) = message(&mut ws).await {
            assert_eq!(serde_json::from_str::<Value>(&exit).unwrap(), cases["exit"]);
            break;
        }
    }
    assert_eq!(rig.close(id(&terminal)).await, cases["closed"]["body"]);
    assert_eq!(
        rig.close(id(&terminal)).await,
        cases["closed_again"]["body"]
    );
    for (label, path, body) in [
        (
            "invalid_size",
            "/api/terminal/create",
            json!({"cols":true,"rows":24}),
        ),
        ("null_body", "/api/terminal/create", Value::Null),
        ("invalid_id", "/api/terminal/close", json!({"id":"x"})),
    ] {
        let (status, value) = rig.request(path, Some(body)).await;
        assert_eq!(status, cases[label]["status"].as_u64().unwrap() as u16);
        assert_eq!(value, cases[label]["body"]);
    }
    rig.finish().await;
}

#[tokio::test]
async fn fifth_replay_attaches_and_owns_input_while_four_other_replays_are_blocked() {
    let rig = Rig::start(false).await;
    let terminal = rig.create().await;
    let tid = id(&terminal);
    let mut original = rig.open(tid, "80", "24", None, None).await.unwrap();
    attached(&mut original).await;
    shell(&mut original, "printf 'old-%s\\n' history\r").await;
    read_until(&mut original, b"old-history\r\n").await;

    let service = rig.tools.terminals();
    let (entered, mut started) = tokio::sync::mpsc::unbounded_channel();
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Mutex::new(gate);
    *service.replay_gate.lock().unwrap() = Some(Arc::new(move || {
        entered.send(()).unwrap();
        let _ = gate.lock().unwrap().recv();
    }));
    let mut blocked = Vec::new();
    for _ in 0..4 {
        let term = rig.create().await;
        blocked.push(rig.open(id(&term), "80", "24", None, None).await.unwrap());
    }
    for _ in 0..4 {
        timeout(WAIT, started.recv()).await.unwrap().unwrap();
    }
    blocked[0]
        .send(Message::Text(
            r#"{"type":"resize","cols":123,"rows":42}"#.into(),
        ))
        .await
        .unwrap();
    timeout(WAIT, async {
        loop {
            let (_, data) = rig.request("/api/terminal/list", None).await;
            if data["terminals"]
                .as_array()
                .unwrap()
                .iter()
                .any(|term| term["cols"] == 123)
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    *service.replay_gate.lock().unwrap() = None;
    let mut replacement = rig.open(tid, "101", "37", None, None).await.unwrap();
    let (info, replay) = attached(&mut replacement).await;
    assert_eq!(info["cols"], 101);
    assert!(memchr::memmem::find(&replay, b"old-history\r\n").is_some());
    closed(&mut original, 4009, "superseded").await;
    shell(
        &mut replacement,
        "stty size; printf 'viewer-%s\\n' current\r",
    )
    .await;
    assert!(
        memchr::memmem::find(
            &read_until(&mut replacement, b"viewer-current\r\n").await,
            b"37 101\r\n"
        )
        .is_some()
    );
    drop(release);
    for (index, mut viewer) in blocked.into_iter().enumerate() {
        assert_eq!(attached(&mut viewer).await.0["type"], "attached");
        if index == 0 {
            shell(&mut viewer, "stty size; printf 'pending-%s\\n' replay\r").await;
            let output = read_until(&mut viewer, b"pending-replay\r\n").await;
            assert!(memchr::memmem::find(&output, b"42 123\r\n").is_some());
        }
    }
    rig.finish().await;
}

#[test]
fn terminal_http_and_replay_progress_while_the_default_blocking_pool_is_full() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            let rig = Rig::start(false).await;
            let terminal = rig.create().await;
            let mut old = rig
                .open(id(&terminal), "80", "24", None, None)
                .await
                .unwrap();
            attached(&mut old).await;
            shell(&mut old, "printf 'history-%s\\n' ready\r").await;
            read_until(&mut old, b"history-ready\r\n").await;

            let (occupied, entered) = tokio::sync::oneshot::channel();
            let (release, gate) = std::sync::mpsc::channel::<()>();
            let holder = tokio::task::spawn_blocking(move || {
                occupied.send(()).unwrap();
                let _ = gate.recv();
            });
            entered.await.unwrap();
            let witness = tokio::task::spawn_blocking(|| ());
            let second = rig.create().await;
            assert_ne!(id(&second), id(&terminal));
            let mut replacement = rig
                .open(id(&terminal), "101", "37", None, None)
                .await
                .unwrap();
            let (info, replay) = attached(&mut replacement).await;
            assert_eq!(info["cols"], 101);
            assert!(memchr::memmem::find(&replay, b"history-ready\r\n").is_some());
            closed(&mut old, 4009, "superseded").await;
            shell(&mut replacement, "stty size; printf 'next-%s\\n' output\r").await;
            let output = read_until(&mut replacement, b"next-output\r\n").await;
            assert!(memchr::memmem::find(&output, b"37 101\r\n").is_some());
            assert!(!witness.is_finished());

            drop(release);
            holder.await.unwrap();
            witness.await.unwrap();
            rig.finish().await;
        });
}

#[tokio::test]
async fn abandoning_or_stopping_serialized_startup_reaps_unpublished_children() {
    use super::{process::Size, service::Create};

    let work = tempfile::tempdir().unwrap();
    let create = || Create {
        cwd: work.path().to_owned(),
        shell: "/bin/sh".into(),
        session_id: None,
        size: Size { cols: 80, rows: 24 },
    };
    for stop in [false, true] {
        let service = super::Terminals::new();
        let (started, mut entered) = tokio::sync::mpsc::unbounded_channel();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = std::sync::Mutex::new(gate);
        *service.pty_started.lock().unwrap() = Some(Arc::new(move |pid| {
            started.send(pid).unwrap();
            let _ = gate.lock().unwrap().recv();
        }));
        let active = {
            let service = service.clone();
            let create = create();
            tokio::spawn(async move { service.create(create).await })
        };
        let pid = timeout(WAIT, entered.recv()).await.unwrap().unwrap() as i32;
        assert!(live_pid(pid));
        assert_eq!(service.count(), 0);
        assert_eq!(service.slots_in_use(), 1);
        let (launched, mut pids) = tokio::sync::mpsc::unbounded_channel();
        *service.pty_started.lock().unwrap() = Some(Arc::new(move |pid| {
            launched.send(pid).unwrap();
        }));
        let mut abandoned = Box::pin(service.create(create()));
        assert!(futures_util::poll!(&mut abandoned).is_pending());
        drop(abandoned);
        let mut waiting = Box::pin(service.create(create()));
        assert!(futures_util::poll!(&mut waiting).is_pending());
        let stopped_start = if stop {
            service.begin_shutdown();
            assert_eq!(
                service.create(create()).await.unwrap_err().kind,
                ErrorKind::Unavailable
            );
            Some(active)
        } else {
            active.abort();
            assert!(
                timeout(WAIT, active)
                    .await
                    .unwrap()
                    .unwrap_err()
                    .is_cancelled()
            );
            None
        };
        drop(release);
        let waiting = timeout(WAIT, waiting).await.unwrap();
        let visible_pid = if let Some(active) = stopped_start {
            assert_eq!(
                timeout(WAIT, active)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap_err()
                    .kind,
                ErrorKind::Unavailable
            );
            assert_eq!(waiting.unwrap_err().kind, ErrorKind::Unavailable);
            None
        } else {
            assert_eq!(service.count(), 1);
            Some(waiting.unwrap().pid as i32)
        };
        timeout(WAIT, service.shutdown()).await.unwrap().unwrap();
        assert_eq!(service.slots_in_use(), 0);
        assert!(!live_pid(pid));
        if let Some(pid) = visible_pid {
            assert_eq!(pids.try_recv().unwrap(), pid as u32);
            assert!(!live_pid(pid));
        }
        assert!(matches!(
            pids.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }
}

#[tokio::test]
async fn a_replay_worker_failure_detaches_only_its_viewer_and_remains_visible() {
    let rig = Rig::start(false).await;
    let terminal = rig.create().await;
    let tid = id(&terminal);
    let service = rig.tools.terminals();
    *service.replay_gate.lock().unwrap() = Some(Arc::new(|| panic!("injected replay panic")));
    let mut broken = rig.open(tid, "80", "24", None, None).await.unwrap();
    closed(&mut broken, 1011, "terminal replay failed").await;
    *service.replay_gate.lock().unwrap() = None;
    let mut recovered = rig.open(tid, "80", "24", None, None).await.unwrap();
    attached(&mut recovered).await;
    shell(&mut recovered, "printf 'replay-%s\\n' recovered\r").await;
    read_until(&mut recovered, b"replay-recovered\r\n").await;
    rig.finish().await;
}

#[tokio::test]
async fn directory_worker_panics_are_reported_and_leave_other_probes_usable() {
    let terminals = super::Terminals::new();
    let error = terminals
        .probe_directory(|| panic!("injected directory panic"))
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Internal);
    assert_eq!(error.detail, "terminal directory probe failed");
    assert_eq!(
        terminals
            .probe_directory(std::env::current_dir)
            .await
            .unwrap(),
        std::env::current_dir().unwrap()
    );
    terminals.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn exit_frame_follows_output_even_when_a_background_job_holds_the_pty_open() {
    let rig = Rig::start(false).await;
    let terminal = rig.create().await;
    let tid = id(&terminal);
    let mut viewer = rig.open(tid, "80", "24", None, None).await.unwrap();
    attached(&mut viewer).await;
    shell(&mut viewer, "nohup sh -c 'printf \"job-%s\\n\" ready >&3; exec sleep 30' </dev/null 2>/dev/null 3>&1 & echo $! > held.pid\r").await;
    read_until(&mut viewer, b"job-ready\r\n").await;
    shell(&mut viewer, "printf 'final-%s\\n' output; exit 7\r").await;
    read_until(&mut viewer, b"final-output\r\n").await;
    expect_exit(&mut viewer).await;
    let job = find_pid(rig.workspace.join("held.pid")).await;
    assert!(live_pid(job));
    let mut replacement = rig.open(tid, "80", "24", None, None).await.unwrap();
    let (_, replay) = attached(&mut replacement).await;
    assert!(memchr::memmem::find(&replay, b"final-output\r\n").is_some());
    expect_exit(&mut replacement).await;
    assert_eq!(rig.close(tid).await, json!({"ok":true,"closed":true}));
    assert!(!live_pid(job));
    rig.finish().await;
}

#[tokio::test]
async fn shutdown_joins_started_directory_probe_after_http_owner_abandons_it() {
    let terminals = super::Terminals::new();
    let (started, entered) = tokio::sync::oneshot::channel();
    let (release, gate) = std::sync::mpsc::channel();
    let caller = {
        let service = terminals.clone();
        tokio::spawn(async move {
            service
                .probe_directory(move || {
                    started.send(()).unwrap();
                    gate.recv().unwrap();
                    std::env::current_dir()
                })
                .await
        })
    };
    entered.await.unwrap();
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    let mut shutdown = Box::pin(terminals.shutdown());
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    release.send(()).unwrap();
    timeout(WAIT, shutdown).await.unwrap().unwrap();
    let refused = terminals
        .probe_directory(|| panic!("directory probe ran after shutdown"))
        .await
        .unwrap_err();
    assert_eq!(refused.kind, ErrorKind::Unavailable);
}

#[tokio::test]
async fn shutdown_joins_started_replay_after_the_viewer_leaves() {
    let rig = Rig::start(false).await;
    let terminal = rig.create().await;
    let terminals = rig.tools.terminals();
    let (started, mut entered) = tokio::sync::mpsc::unbounded_channel();
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Mutex::new(gate);
    *terminals.replay_gate.lock().unwrap() = Some(Arc::new(move || {
        started.send(()).unwrap();
        let _ = gate.lock().unwrap().recv();
    }));
    let size = super::process::Size { cols: 80, rows: 24 };
    let attachment = terminals.attach(id(&terminal), size).ok().unwrap();
    timeout(WAIT, entered.recv()).await.unwrap().unwrap();
    drop(attachment);

    let mut shutdown = Box::pin(terminals.shutdown());
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    timeout(WAIT, async {
        while terminals.slots_in_use() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    drop(release);
    timeout(WAIT, shutdown).await.unwrap().unwrap();
    rig.finish().await;
}

#[tokio::test]
async fn workspace_honors_disjoint_ranges_and_ignores_excessive_raw_members() {
    let rig = Rig::start(false).await;
    let file = rig.workspace.join("ranges.txt");
    let contents: Vec<u8> = (0..220).map(|i| b'a' + (i % 26) as u8).collect();
    tokio::fs::write(&file, &contents).await.unwrap();
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("path", file.to_str().unwrap())
        .finish();
    let endpoint = rig.url(&format!("/api/workspace/read?{query}"));
    let members = |n| {
        format!(
            "bytes={}",
            (0..n)
                .map(|i| format!("{}-{}", 2 * i, 2 * i))
                .collect::<Vec<_>>()
                .join(",")
        )
    };
    let multi = rig
        .http
        .get(&endpoint)
        .header("range", members(17))
        .send()
        .await
        .unwrap();
    assert_eq!(multi.status(), 206);
    let boundary = multi.headers()["content-type"]
        .to_str()
        .unwrap()
        .strip_prefix("multipart/byteranges; boundary=")
        .unwrap()
        .to_owned();
    let body = multi.text().await.unwrap();
    let parts: Vec<_> = body.split(&format!("--{boundary}")).collect();
    assert_eq!(parts.len(), 19);
    for (i, part) in parts[1..18].iter().enumerate() {
        let offset = i * 2;
        assert_eq!(
            *part,
            format!(
                "\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Range: bytes {offset}-{offset}/220\r\n\r\n{}\r\n",
                char::from(contents[offset])
            )
        );
    }
    let full = rig
        .http
        .get(&endpoint)
        .header("range", members(101))
        .send()
        .await
        .unwrap();
    assert_eq!(full.status(), 200);
    assert!(!full.headers().contains_key("content-range"));
    assert_eq!(full.bytes().await.unwrap(), contents);
    let head = rig
        .http
        .head(&endpoint)
        .header("range", members(17))
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 206);
    assert!(head.bytes().await.unwrap().is_empty());
    rig.finish().await;
}

#[test]
fn terminal_expands_home_without_following_a_named_users_workspace() {
    use super::routes::expand_home;
    use std::path::Path;
    let current = dirs::home_dir().unwrap();
    assert_eq!(expand_home(Path::new("~")).unwrap(), current);
    assert_eq!(
        expand_home(Path::new("~/sample")).unwrap(),
        current.join("sample")
    );
    let named = expand_home(Path::new("~root/synthetic-pty-path")).unwrap();
    assert!(named.is_absolute());
    assert_eq!(named.file_name().unwrap(), "synthetic-pty-path");
    assert!(expand_home(Path::new("~wing-pty-no-such-user-61079/path")).is_err());
    assert_eq!(
        expand_home(Path::new("relative/path")).unwrap(),
        PathBuf::from("relative/path")
    );
}

#[tokio::test]
async fn ninth_directory_probe_finishes_while_eight_are_blocked_and_shutdown_drains() {
    let terminals = super::Terminals::new();
    let mut calls = Vec::new();
    let (entered, mut started) = tokio::sync::mpsc::unbounded_channel();
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let gate = Arc::new(std::sync::Mutex::new(gate));
    for _ in 0..8 {
        let (service, entered, gate) = (terminals.clone(), entered.clone(), gate.clone());
        calls.push(tokio::spawn(async move {
            service
                .probe_directory(move || {
                    entered.send(()).unwrap();
                    let _ = gate.lock().unwrap().recv();
                    std::env::current_dir()
                })
                .await
        }));
    }
    for _ in 0..8 {
        timeout(WAIT, started.recv()).await.unwrap().unwrap();
    }
    let ninth = timeout(WAIT, terminals.probe_directory(std::env::current_dir)).await;
    let mut shutdown = Box::pin(terminals.shutdown());
    let pending = futures_util::poll!(&mut shutdown).is_pending();
    drop(release);
    for call in calls {
        timeout(WAIT, call).await.unwrap().unwrap().unwrap();
    }
    assert_eq!(ninth.unwrap().unwrap(), std::env::current_dir().unwrap());
    assert!(pending);
    timeout(WAIT, shutdown).await.unwrap().unwrap();
    let stopped = terminals
        .attach("unused", super::process::Size { cols: 80, rows: 24 })
        .err()
        .unwrap();
    assert_eq!(stopped.0, 1001);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancelled_close_and_drain_keep_the_pty_and_job_until_recovery() {
    use crate::config::RuntimeDrain;

    let rig = Rig::start(false).await;
    let terminals = rig.tools.terminals();
    let resume = CancellationToken::new();
    let _resume_on_drop = resume.clone().drop_guard();
    terminals.block_cleanup(resume.clone());
    let terminal = rig.create().await;
    let sid = terminal["pid"].as_i64().unwrap() as i32;
    let mut viewer = rig
        .open(id(&terminal), "80", "24", None, None)
        .await
        .unwrap();
    attached(&mut viewer).await;
    shell(&mut viewer, "trap '' HUP TERM; nohup sh -c 'echo \"$$\" > closing.pid; exec sleep 30' </dev/null >/dev/null 2>&1 &\r").await;
    let job = find_pid(rig.workspace.join("closing.pid")).await;
    assert_ne!(unsafe { libc::getpgid(job) }, sid);

    let mut close = Box::pin(terminals.close(id(&terminal)));
    assert!(futures_util::poll!(&mut close).is_pending());
    drop(close);
    closed(&mut viewer, 1000, "terminal closed").await;
    let mut first = Box::pin(RuntimeDrain::drain(rig.tools.as_ref()));
    let _ = futures_util::poll!(&mut first);
    drop(first);

    let (left, right) = timeout(WAIT, async {
        tokio::join!(rig.tools.drain(), rig.tools.drain())
    })
    .await
    .unwrap();
    for failure in [left, right] {
        assert_eq!(failure.unwrap_err().kind, ErrorKind::Unavailable);
    }
    assert!(live_pid(sid) && live_pid(job));
    assert_eq!(terminals.slots_in_use(), 1);

    resume.cancel();
    let settled = || async {
        loop {
            match rig.tools.drain().await {
                Ok(warning) => return warning.unwrap(),
                Err(error) => assert_eq!(error.kind, ErrorKind::Unavailable),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let (left, right) = timeout(WAIT, async { tokio::join!(settled(), settled()) })
        .await
        .unwrap();
    assert_eq!(left.kind, ErrorKind::Internal);
    assert_eq!(left.detail, right.detail);
    assert!(left.detail.contains("cleanup temporarily blocked"));
    assert_eq!(unsafe { libc::getsid(sid) }, -1);
    assert!(!live_pid(job));
    assert_eq!(terminals.slots_in_use(), 0);
    assert_eq!(
        rig.finish_with_result().await.unwrap_err().detail,
        left.detail
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn runtime_scope_keeps_real_instance_lock_until_tools_settle() {
    const CHILD: &str = "S6_DRAIN_TEST_ROOT";
    match std::env::var_os(CHILD) {
        Some(root) => scope_lock_proof(std::path::Path::new(&root)).await,
        None => {
            let root = tempfile::tempdir().unwrap();
            let outcome = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tools::terminal::tests::runtime_scope_keeps_real_instance_lock_until_tools_settle", "--nocapture"])
                .env(CHILD, root.path())
                .env("HOME", root.path())
                .env("WING_HOME", root.path().join("wing"))
                .env("WING_SESSIONS_PATH", root.path().join("sessions"))
                .env_remove("WING_SESSION_ID")
                .output().unwrap();
            assert!(
                outcome.status.success(),
                "stdout={}\nstderr={}",
                String::from_utf8_lossy(&outcome.stdout),
                String::from_utf8_lossy(&outcome.stderr)
            );
            assert!(String::from_utf8_lossy(&outcome.stdout).contains("1 passed"));
        }
    }
}

#[cfg(target_os = "linux")]
async fn scope_lock_proof(root: &std::path::Path) {
    use crate::config::{
        ConfigService, PendingRuntime, PreparedRuntime, RuntimeAssembler, RuntimeScope, Snapshot,
        reload::{OperationalReload, ProviderCommit},
    };
    use platform::{
        BindAddress, DEFAULT_HOST, InstanceLock, LockError, PlatformBoot, PlatformRoutes,
    };
    use std::sync::{
        Mutex,
        atomic::{AtomicI32, Ordering},
    };
    use tokio::sync::{Notify, oneshot};

    struct Ordered {
        events: Arc<Mutex<Vec<&'static str>>>,
        label: &'static str,
        shell: Option<Arc<AtomicI32>>,
    }

    #[async_trait::async_trait]
    impl Shutdown for Ordered {
        async fn shutdown(&self) -> Result<()> {
            if let Some(shell) = &self.shell {
                let pid = shell.load(Ordering::Acquire);
                assert!(pid > 0);
                assert_eq!(unsafe { libc::getsid(pid) }, -1);
            }
            self.events.lock().unwrap().push(self.label);
            Ok(())
        }
    }

    struct Assembly {
        tools: Arc<tools::Tools>,
        events: Arc<Mutex<Vec<&'static str>>>,
        shell: Arc<AtomicI32>,
    }

    #[async_trait::async_trait]
    impl OperationalReload for Assembly {
        async fn configuration_changed(&self, _: &Snapshot, _: &CancellationToken) -> Result<()> {
            Ok(())
        }
        async fn prepare_providers(
            &self,
            _: Arc<Snapshot>,
            _: &CancellationToken,
        ) -> Result<ProviderCommit> {
            Ok(Box::new(|| Ok(0)))
        }
        async fn refresh_resources(&self, _: &CancellationToken) -> Result<()> {
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl RuntimeAssembler for Arc<Assembly> {
        async fn configure_log(&self, _: &str, _: &CancellationToken) -> Result<()> {
            Ok(())
        }
        async fn assemble(
            &self,
            _: &PendingRuntime,
            scope: &mut RuntimeScope,
        ) -> Result<PreparedRuntime> {
            scope.register(Arc::new(Ordered {
                events: self.events.clone(),
                label: "dependency",
                shell: Some(self.shell.clone()),
            }))?;
            scope.register_drain(self.tools.clone())?;
            scope.register(Arc::new(Ordered {
                events: self.events.clone(),
                label: "caller",
                shell: None,
            }))?;
            Ok(PreparedRuntime {
                router: axum::Router::new(),
                reload: self.clone(),
            })
        }
        async fn prepare_background(
            &self,
            _: &PendingRuntime,
            _: &PreparedRuntime,
            _: &mut RuntimeScope,
        ) -> Result<()> {
            Ok(())
        }
    }

    struct ConfigShutdown {
        config: Arc<ConfigService>,
        pending: Notify,
    }

    #[async_trait::async_trait]
    impl Shutdown for ConfigShutdown {
        async fn shutdown(&self) -> Result<()> {
            let mut first = Box::pin(self.config.drain_runtime());
            assert!(futures_util::poll!(&mut first).is_pending());
            drop(first);
            loop {
                match self.config.drain_runtime().await {
                    Ok(warning) => return warning.map_or(Ok(()), Err),
                    Err(error) => {
                        assert_eq!(error.kind, ErrorKind::Unavailable);
                        assert!(error.detail.contains("cleanup temporarily blocked"));
                        self.pending.notify_one();
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
        }
    }

    let core = root.join("wing/core");
    std::fs::create_dir_all(&core).unwrap();
    let minimal = include_str!("../../config/fixtures/minimal.yaml");
    std::fs::write(
        core.join("config.yaml"),
        format!("{minimal}\ngateway: {{auth: {{enabled: false}}}}\n"),
    )
    .unwrap();
    let boot = crate::config::boot().await.unwrap();
    let paths = boot.paths.clone();
    let platform_boot = PlatformBoot::from_config(
        &boot,
        BindAddress {
            host: Some(DEFAULT_HOST.into()),
            port: Some(0),
        },
    )
    .unwrap();
    let backing = storage::open(
        Paths {
            core: root.join("storage"),
            sessions: root.join("storage/sessions"),
        },
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let tools = tools::new(boot.source.clone(), backing.spills.clone()).unwrap();
    let resume = CancellationToken::new();
    let _resume_on_drop = resume.clone().drop_guard();
    tools.terminals().block_cleanup(resume.clone());
    let events = Arc::new(Mutex::new(Vec::new()));
    let shell = Arc::new(AtomicI32::new(0));
    let assembly = Arc::new(Assembly {
        tools: tools.clone(),
        events: events.clone(),
        shell: shell.clone(),
    });
    let config = Arc::new(ConfigShutdown {
        config: boot.service.clone(),
        pending: Notify::new(),
    });
    let (notify, ready) = oneshot::channel();
    let gateway = tokio::spawn(platform::run_gateway(
        BindAddress::default(),
        platform_boot,
        {
            let config = config.clone();
            move |context| async move {
                context.register_process_shutdown(config.clone())?;
                let report = config.config.install_runtime(Arc::new(assembly)).await?;
                assert!(report.setup_mode_exited);
                notify.send(context.listen_addr).unwrap();
                Ok(PlatformRoutes::default())
            }
        },
    ));
    let address = timeout(WAIT, ready).await.unwrap().unwrap();
    let info = tools
        .terminals()
        .create(super::service::Create {
            cwd: root.to_owned(),
            shell: "/bin/bash".into(),
            session_id: None,
            size: super::process::Size { cols: 80, rows: 24 },
        })
        .await
        .unwrap();
    let pid = info.pid as i32;
    shell.store(pid, Ordering::Release);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let reply = client
        .post(format!("http://{address}/api/shutdown"))
        .send()
        .await
        .unwrap();
    assert!(reply.status().is_success(), "{}", reply.status());
    timeout(WAIT, config.pending.notified()).await.unwrap();
    assert!(live_pid(pid));
    assert_eq!(*events.lock().unwrap(), ["caller"]);
    assert!(matches!(
        InstanceLock::acquire(&paths, DEFAULT_HOST, 0),
        Err(LockError::Occupied(_))
    ));

    resume.cancel();
    let final_error = timeout(WAIT, gateway).await.unwrap().unwrap().unwrap_err();
    let platform::StartupError::Services(error) = final_error else {
        panic!("{final_error:?}")
    };
    assert_eq!(error.kind, ErrorKind::Internal);
    assert!(error.detail.contains("cleanup temporarily blocked"));
    assert_eq!(*events.lock().unwrap(), ["caller", "dependency"]);
    assert_eq!(tools.terminals().slots_in_use(), 0);
    let _reacquired = InstanceLock::acquire(&paths, DEFAULT_HOST, 0).unwrap();
    backing.shutdown.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn screen_panic_leaves_the_pty_owner_recoverable() {
    use crate::config::RuntimeDrain;

    let rig = Rig::start(false).await;
    let terminals = rig.tools.terminals();
    let resume = CancellationToken::new();
    let _resume_on_drop = resume.clone().drop_guard();
    terminals.block_cleanup(resume.clone());
    let panic_now = CancellationToken::new();
    terminals.panic_during_io(panic_now.clone());
    let terminal = rig.create().await;
    let sid = terminal["pid"].as_i64().unwrap() as i32;
    let mut viewer = rig
        .open(id(&terminal), "80", "24", None, None)
        .await
        .unwrap();
    attached(&mut viewer).await;
    shell(&mut viewer, "trap '' HUP TERM; nohup sh -c 'echo \"$$\" > panic-job.pid; exec sleep 30' </dev/null >/dev/null 2>&1 &\r").await;
    let job = find_pid(rig.workspace.join("panic-job.pid")).await;
    assert_ne!(unsafe { libc::getpgid(job) }, sid);
    panic_now.cancel();
    closed(&mut viewer, 1011, "terminal I/O failed").await;
    rig.tools.begin_shutdown_reporting();
    let pending = timeout(WAIT, rig.tools.wait_for_pending_cleanup())
        .await
        .unwrap();
    assert_eq!(pending.kind, ErrorKind::Unavailable);
    assert_eq!(
        rig.tools.drain().await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    assert!(live_pid(sid) && live_pid(job));
    assert_eq!(terminals.slots_in_use(), 1);

    resume.cancel();
    let warning = timeout(WAIT, async {
        loop {
            if let Ok(warning) = rig.tools.drain().await {
                break warning.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(warning.kind, ErrorKind::Internal);
    assert!(warning.detail.contains("I/O task panicked"));
    assert_eq!(unsafe { libc::getsid(sid) }, -1);
    assert!(!live_pid(job));
    assert_eq!(terminals.slots_in_use(), 0);
    rig.finish_with_result().await.unwrap_err();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn reap_counts_one_late_cleanup_after_reporting_pending() {
    let rig = Rig::start(false).await;
    let terminals = rig.tools.terminals();
    let resume = CancellationToken::new();
    let _resume_on_drop = resume.clone().drop_guard();
    terminals.block_cleanup(resume.clone());
    let terminal = rig.create().await;
    let pid = terminal["pid"].as_i64().unwrap() as i32;
    let future = Instant::now() + Duration::from_secs(31 * 60);
    assert!(
        timeout(WAIT, terminals.reap_at(future))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(terminals.reaped().idle, 0);
    assert!(live_pid(pid));
    assert_eq!(terminals.slots_in_use(), 1);
    let (status, body) = rig
        .request("/api/terminal/close", Some(json!({"id": id(&terminal)})))
        .await;
    assert_eq!(status, 503);
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("cleanup is pending")
    );

    resume.cancel();
    timeout(WAIT, async {
        while terminals.reaped().idle == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(unsafe { libc::getsid(pid) }, -1);
    assert_eq!(terminals.slots_in_use(), 0);
    assert!(terminals.reap_at(future).await.is_empty());
    assert_eq!(terminals.reaped().idle, 1);
    assert!(!terminals.close(id(&terminal)).await.unwrap());
    rig.finish_with_result().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shutdown_kills_the_shell_group_when_hangup_and_term_are_ignored() {
    use std::os::unix::fs::PermissionsExt;
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("stubborn-shell");
    std::fs::write(
        &path,
        "#!/bin/sh\ntrap '' HUP TERM\nsleep 30 &\nprintf '%s\\n' \"$!\" > child.pid\nwait\n",
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let terminals = super::Terminals::new();
    let info = terminals
        .create(super::service::Create {
            cwd: work.path().to_owned(),
            shell: path.to_str().unwrap().to_owned(),
            session_id: None,
            size: super::process::Size { cols: 80, rows: 24 },
        })
        .await
        .unwrap();
    let sid = info.pid as i32;
    let child = find_pid(work.path().join("child.pid")).await;
    assert_eq!(unsafe { libc::getpgid(child) }, sid);
    assert!(live_pid(sid) && live_pid(child));
    timeout(WAIT, terminals.shutdown()).await.unwrap().unwrap();
    assert_eq!(unsafe { libc::getsid(sid) }, -1);
    assert!(!live_pid(child));
    assert_eq!(terminals.slots_in_use(), 0);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shutdown_checks_the_main_group_even_after_the_shell_has_exited() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("leader-exits");
    std::fs::write(&path, "#!/bin/sh\n( trap '' HUP TERM; echo ready > readiness; exec sleep 30 ) &\nprintf '%s\\n' \"$!\" > group.pid\nwhile [ ! -e readiness ]; do sleep 0.01; done\nexit 0\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let terminals = super::Terminals::new();
    let info = terminals
        .create(super::service::Create {
            cwd: work.path().to_owned(),
            shell: path.to_str().unwrap().to_owned(),
            session_id: None,
            size: super::process::Size { cols: 80, rows: 24 },
        })
        .await
        .unwrap();
    let sid = info.pid as i32;
    let member = find_pid(work.path().join("group.pid")).await;
    timeout(WAIT, async {
        while live_pid(sid) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(unsafe { libc::getpgid(member) }, sid);
    assert!(live_pid(member));
    timeout(WAIT, terminals.shutdown()).await.unwrap().unwrap();
    assert!(!live_pid(member));
    assert_eq!(unsafe { libc::getsid(sid) }, -1);
    assert_eq!(terminals.slots_in_use(), 0);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn supervised_reaper_joins_the_cycle_already_started_by_create() {
    let rig = Rig::start(false).await;
    let terminal = rig.create().await;
    let terminals = rig.tools.terminals();
    let stop = CancellationToken::new();
    let mut supervisor = Box::pin(terminals.run(stop.clone()));
    assert!(futures_util::poll!(&mut supervisor).is_pending());
    let future = Instant::now() + Duration::from_secs(31 * 60);
    assert_eq!(
        terminals.reap_at(future).await,
        vec![id(&terminal).to_owned()]
    );
    assert!(terminals.reap_at(future).await.is_empty());
    assert_eq!(terminals.reaped().idle, 1);
    stop.cancel();
    supervisor.await.unwrap();
    rig.finish().await;
}

#[tokio::test]
async fn replacement_input_follows_the_staged_chunk_and_discards_unstaged_old_bytes() {
    use std::os::unix::fs::PermissionsExt;

    let rig = Rig::start(false).await;
    let reader = rig.workspace.join("ordered-input");
    std::fs::write(
        &reader,
        br#"#!/usr/bin/python3
import os, termios, tty
from pathlib import Path

tty.setraw(0)
os.write(1, b'raw-ready')
first = os.read(0, 1)
os.write(1, b'chunk-staged')
with open('release', 'rb') as gate:
    assert gate.read(1) == b'!'
data = bytearray(first)
while len(data) < 65536 + 4:
    data.extend(os.read(0, 65536 + 4 - len(data)))
assert data == b'A' * 65536 + b'next', (len(data), data[-16:])
assert termios.tcgetwinsize(0) == (37, 101)
Path('record').write_bytes(data)
os.write(1, b'ordered-complete')
raise SystemExit(7)
"#,
    )
    .unwrap();
    std::fs::set_permissions(&reader, std::fs::Permissions::from_mode(0o755)).unwrap();
    let gate = rig.workspace.join("release");
    nix::unistd::mkfifo(&gate, nix::sys::stat::Mode::S_IRWXU).unwrap();
    let (status, body) = rig
        .request(
            "/api/terminal/create",
            Some(json!({
                "cols":80, "rows":24, "cwd":rig.workspace, "shell": reader,
            })),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let terminal = &body["terminal"];
    let tid = id(terminal);
    let mut first = rig.open(tid, "80", "24", None, None).await.unwrap();
    let (_, replay) = attached(&mut first).await;
    if !replay.ends_with(b"raw-ready") {
        read_until(&mut first, b"raw-ready").await;
    }
    shell(&mut first, vec![b'A'; 2 * 65536]).await;
    read_until(&mut first, b"chunk-staged").await;
    first
        .send(Message::Ping(Bytes::from_static(b"stage")))
        .await
        .unwrap();
    assert_eq!(
        message(&mut first).await,
        Message::Pong(Bytes::from_static(b"stage"))
    );
    shell(
        &mut first,
        Bytes::from_static(b"discard this queued message"),
    )
    .await;

    let mut next = rig.open(tid, "100", "36", None, None).await.unwrap();
    let (_, replay) = attached(&mut next).await;
    assert!(replay.ends_with(b"chunk-staged"));
    closed(&mut first, 4009, "superseded").await;
    next.send(Message::Text(
        json!({"type":"resize","cols":101,"rows":37})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    shell(&mut next, Bytes::from_static(b"next")).await;
    let file = std::fs::OpenOptions::new().write(true).open(gate).unwrap();
    std::io::Write::write_all(&mut &file, b"!").unwrap();
    read_until(&mut next, b"ordered-complete").await;
    expect_exit(&mut next).await;
    assert_eq!(
        std::fs::read(rig.workspace.join("record")).unwrap(),
        [vec![b'A'; 65536], b"next".to_vec()].concat()
    );
    assert_eq!(rig.close(tid).await, json!({"ok":true,"closed":true}));
    assert!(!live_pid(terminal["pid"].as_i64().unwrap() as i32));
    rig.finish().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn explicit_close_follows_a_late_job_handoff_during_unrelated_forks() {
    let rig = Rig::start(false).await;
    std::fs::write(
        rig.workspace.join("handoff.py"),
        r#"import os, pathlib, signal, time
signal.signal(signal.SIGHUP, signal.SIG_IGN)
signal.signal(signal.SIGTERM, signal.SIG_IGN)
pathlib.Path('parent.pid').write_text(str(os.getpid()))
while not pathlib.Path('handoff').exists(): time.sleep(0.005)
if os.fork(): os._exit(0)
os.setpgid(0, 0)
pathlib.Path('late.pid').write_text(str(os.getpid()))
time.sleep(30)
"#,
    )
    .unwrap();
    let mut churn = tokio::process::Command::new("/bin/sh")
        .args(["-c", "while /bin/true; do echo fork; done"])
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut forks = BufReader::new(churn.stdout.take().unwrap()).lines();
    assert_eq!(forks.next_line().await.unwrap().as_deref(), Some("fork"));

    let terminal = rig.create().await;
    let sid = terminal["pid"].as_i64().unwrap() as i32;
    let mut viewer = rig
        .open(id(&terminal), "80", "24", None, None)
        .await
        .unwrap();
    attached(&mut viewer).await;
    shell(
        &mut viewer,
        format!("{PYTHON} handoff.py </dev/null >/dev/null 2>&1 &\r"),
    )
    .await;
    let parent = find_pid(rig.workspace.join("parent.pid")).await;
    assert_eq!(unsafe { libc::getsid(parent) }, sid);
    let close = rig.close(id(&terminal));
    let handoff = async {
        closed(&mut viewer, 1000, "terminal closed").await;
        std::fs::write(rig.workspace.join("handoff"), b"").unwrap();
        let late = find_pid(rig.workspace.join("late.pid")).await;
        assert_eq!(unsafe { libc::getsid(late) }, sid);
        assert_eq!(unsafe { libc::getpgid(late) }, late);
        late
    };
    let keep_forking = async {
        while let Some(line) = forks.next_line().await.unwrap() {
            assert_eq!(line, "fork");
        }
        std::future::pending::<()>().await;
    };
    let (result, late) = tokio::select! {
        result = async { tokio::join!(close, handoff) } => result,
        () = keep_forking => unreachable!(),
    };
    assert_eq!(result, json!({"ok":true,"closed":true}));
    assert!(!live_pid(late) && !live_pid(parent) && !live_pid(sid));
    churn.kill().await.unwrap();
    rig.finish().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn explicit_close_cleans_job_behind_a_live_parent_that_left_the_session() {
    let rig = Rig::start(false).await;
    std::fs::write(
        rig.workspace.join("escaped.py"),
        r#"import os, pathlib, signal, time
signal.signal(signal.SIGHUP, signal.SIG_IGN)
signal.signal(signal.SIGTERM, signal.SIG_IGN)
if os.fork(): os._exit(0)
if not os.fork():
    pathlib.Path('stranded.pid').write_text(str(os.getpid()))
    time.sleep(30)
    os._exit(0)
os.setsid()
pathlib.Path('escaped.pid').write_text(str(os.getpid()))
os.wait()
time.sleep(30)
"#,
    )
    .unwrap();
    let terminal = rig.create().await;
    let sid = terminal["pid"].as_i64().unwrap() as i32;
    let mut viewer = rig
        .open(id(&terminal), "80", "24", None, None)
        .await
        .unwrap();
    attached(&mut viewer).await;
    shell(
        &mut viewer,
        format!("{PYTHON} escaped.py </dev/null >/dev/null 2>&1 &\r"),
    )
    .await;
    let escaped = find_pid(rig.workspace.join("escaped.pid")).await;
    let stranded = find_pid(rig.workspace.join("stranded.pid")).await;
    assert_eq!(unsafe { libc::getsid(escaped) }, escaped);
    assert_eq!(unsafe { libc::getsid(stranded) }, sid);
    assert_eq!(
        rig.close(id(&terminal)).await,
        json!({"ok":true,"closed":true})
    );
    closed(&mut viewer, 1000, "terminal closed").await;
    assert!(live_pid(escaped));
    assert!(!live_pid(stranded));
    assert_eq!(unsafe { libc::kill(escaped, libc::SIGKILL) }, 0);
    rig.finish().await;
}

#[tokio::test]
async fn terminal_rejects_an_invalid_utf8_frame_with_a_protocol_reason() {
    use tokio_tungstenite::tungstenite::protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    };

    let rig = Rig::start(false).await;
    let terminal = rig.create().await;
    let mut viewer = rig
        .open(id(&terminal), "80", "24", None, None)
        .await
        .unwrap();
    attached(&mut viewer).await;
    viewer
        .send(Message::Frame(Frame::message(
            Bytes::from_static(b"\xff"),
            OpCode::Data(Data::Text),
            true,
        )))
        .await
        .unwrap();
    closed(&mut viewer, 1007, "invalid terminal text").await;
    assert_eq!(
        rig.close(id(&terminal)).await,
        json!({"ok":true,"closed":true})
    );
    rig.finish().await;
}

#[tokio::test]
async fn websocket_oversize_and_fragment_errors_keep_the_shell_available() {
    use tokio_tungstenite::tungstenite::protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    };

    let rig = Rig::start(false).await;
    let terminal = rig.create().await;
    let tid = id(&terminal);
    let mut size = rig.open(tid, "80", "24", None, None).await.unwrap();
    attached(&mut size).await;
    size.send(Message::Frame(Frame::message(
        Bytes::from(vec![0; 16 << 20]),
        OpCode::Data(Data::Binary),
        false,
    )))
    .await
    .unwrap();
    size.send(Message::Frame(Frame::message(
        Bytes::from_static(b"1"),
        OpCode::Data(Data::Continue),
        true,
    )))
    .await
    .unwrap();
    closed(&mut size, 1009, "terminal frame too large").await;

    let mut malformed = rig.open(tid, "80", "24", None, None).await.unwrap();
    attached(&mut malformed).await;
    malformed
        .send(Message::Frame(Frame::message(
            Bytes::from_static(b"unstarted"),
            OpCode::Data(Data::Continue),
            true,
        )))
        .await
        .unwrap();
    closed(&mut malformed, 1002, "invalid terminal frame").await;
    let mut healthy = rig.open(tid, "80", "24", None, None).await.unwrap();
    attached(&mut healthy).await;
    shell(&mut healthy, "printf 'healthy-%s\\n' terminal\r").await;
    read_until(&mut healthy, b"healthy-terminal\r\n").await;
    healthy.close(None).await.unwrap();
    assert_eq!(rig.close(tid).await, json!({"ok":true,"closed":true}));
    rig.finish().await;
}

#[tokio::test]
async fn failed_shell_exec_leaves_the_terminal_slot_reusable() {
    use std::os::unix::fs::PermissionsExt;

    let rig = Rig::start(false).await;
    let invalid = rig.workspace.join("broken-shebang");
    std::fs::write(&invalid, b"#!/nonexistent-wing-shell-interpreter\n").unwrap();
    std::fs::set_permissions(&invalid, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (code, result) = rig
        .request(
            "/api/terminal/create",
            Some(json!({"cols":80,"rows":24,"shell":invalid})),
        )
        .await;
    assert_eq!(code, 400, "{result}");
    assert!(result["detail"].as_str().unwrap().contains("No such file"));
    assert_eq!(rig.tools.terminals().slots_in_use(), 0);
    let terminal = rig.create().await;
    assert_eq!(
        rig.close(id(&terminal)).await,
        json!({"ok":true,"closed":true})
    );
    rig.finish().await;
}
