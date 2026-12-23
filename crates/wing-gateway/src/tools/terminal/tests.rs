use std::{path::PathBuf, sync::Arc, time::Duration};

use axum::middleware;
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
use tokio_util::task::TaskTracker;

use crate::{
    agent,
    boundary::{
        BackgroundService, CancellationToken, Document, ErrorKind, GatewayError, Result, Shutdown,
        agent::AgentDependencies,
        config::{
            AgentTemplate, ConfigSnapshot, ConfigSource, ModelBinding, Paths, ProviderConfig,
        },
        session::{SessionAccess, SessionDependencies},
    },
    platform::{self, AccessMode, AuthPolicy, RequestPolicy},
    provider, services, session, storage, tools,
};

use super::{history::History, routes::UpgradeOwner};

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
    tracker: TaskTracker,
    store: storage::Storage,
    provider: Arc<dyn Shutdown>,
    sessions: Arc<session::Sessions>,
    tools: Arc<tools::Tools>,
    settings: Arc<Settings>,
    registry: Arc<platform::ws::Registry>,
}

impl Rig {
    async fn start(auth: bool, allow_upgrade: bool) -> Self {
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
        let tracker = TaskTracker::new();
        let mut terminal_ws = tools::terminal_websocket(tools.clone(), policy.ws_authorizer());
        if allow_upgrade {
            let jobs = tracker.clone();
            let stop = stop.clone();
            terminal_ws = terminal_ws.layer(middleware::from_fn(
                move |mut request: axum::extract::Request, next: middleware::Next| {
                    let jobs = jobs.clone();
                    let owner = UpgradeOwner::new(stop.clone(), move |job| {
                        if jobs.is_closed() {
                            return Err(GatewayError::new(
                                ErrorKind::Unavailable,
                                "test owner closed",
                            ));
                        }
                        jobs.spawn(job);
                        Ok(())
                    });
                    request.extensions_mut().insert(owner);
                    async move { next.run(request).await }
                },
            ));
        }
        let (main_ws, registry) = platform::ws::new(platform::ws::Dependencies {
            authenticate: policy.ws_authorizer(),
            sessions: Some(sessions.clone()),
            tool_hosts: Some(tools.clone()),
        });
        let router = platform::app_router(
            policy,
            stop.clone(),
            vec![tools::routes(tools.clone(), lookup), terminal_ws, main_ws],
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
            tracker,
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
        self.stop.cancel();
        timeout(WAIT, self.server).await.unwrap().unwrap().unwrap();
        self.tracker.close();
        timeout(WAIT, self.tracker.wait()).await.unwrap();
        self.registry.shutdown().await.unwrap();
        self.sessions.shutdown().await.unwrap();
        self.tools.shutdown().await.unwrap();
        self.provider.shutdown().await.unwrap();
        self.store.shutdown.shutdown().await.unwrap();
        drop(self.directory);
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
            output.extend_from_slice(&bytes);
            if memchr::memmem::find(&output, needle).is_some() {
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
    let no_owner = Rig::start(false, false).await;
    let terminal = no_owner.create().await;
    assert!(
        matches!(no_owner.open(id(&terminal),"80","24",None,None).await,Err(tokio_tungstenite::tungstenite::Error::Http(response)) if response.status()==503)
    );
    no_owner.finish().await;

    let rig = Rig::start(true, true).await;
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
async fn replacement_and_exit_replay_are_repeatable_on_real_sockets() {
    let rig = Rig::start(false, true).await;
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
    let rig = Rig::start(false, true).await;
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
    timeout(WAIT, async {
        while live_pid(pid) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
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

fn live_pid(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|line| {
            line.rsplit_once(") ")
                .map(|(_, tail)| !tail.starts_with('Z'))
        })
        .unwrap_or(false)
}

#[tokio::test]
async fn terminal_reap_reclaims_capacity_and_exempts_attached_viewer() {
    let rig = Rig::start(false, true).await;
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
    let service = terminals.clone();
    let owned = stop.clone();
    let periodic = tokio::spawn(async move { service.run(owned).await });
    tokio::task::yield_now().await;
    let rejected = timeout(
        Duration::from_millis(100),
        terminals.run(CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(rejected.unwrap_err().kind, ErrorKind::Conflict);
    stop.cancel();
    periodic.await.unwrap().unwrap();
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
    let rig = Rig::start(true, true).await;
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
    let rig = Rig::start(true, true).await;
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
async fn python_client_wait_closed_and_sdk_standard_tools_when_requested() {
    use crate::boundary::tools::ToolExecutor;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let Some(python) = std::env::var_os("S6_PTY_PYTHON") else {
        return;
    };
    let rig = Rig::start(true, true).await;
    let script =
        PathBuf::from(std::env::var_os("PTY_EVIDENCE").unwrap()).join("client-loopback.py");
    let mut child = tokio::process::Command::new(python)
        .arg(script)
        .arg(rig.url(""))
        .arg(&rig.workspace)
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
    loop {
        let line = timeout(Duration::from_secs(120), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .expect("Python loopback exited before SDK registration");
        println!("{line}");
        if line == "SDK ready" {
            break;
        }
    }
    let request = crate::tools::tests::bound_request(
        &rig.tools,
        "python.pty.Write",
        json!({"path":"sdk.txt","content":"native SDK host"}),
    );
    let write = rig
        .tools
        .execute(request, CancellationToken::new())
        .await
        .unwrap();
    assert!(write.success, "{}", write.content);
    assert_eq!(
        tokio::fs::read(rig.workspace.join("sdk.txt"))
            .await
            .unwrap(),
        b"native SDK host"
    );
    let request = crate::tools::tests::bound_request(
        &rig.tools,
        "python.pty.Read",
        json!({"path":"sdk.txt"}),
    );
    let read = rig
        .tools
        .execute(request, CancellationToken::new())
        .await
        .unwrap();
    assert!(read.success && read.content.contains("native SDK host"));
    let request = crate::tools::tests::bound_request(&rig.tools, "python.pty.Failure", json!({}));
    let failure = rig
        .tools
        .execute(request, CancellationToken::new())
        .await
        .unwrap();
    assert!(!failure.success && failure.content.contains("intentional SDK error"));
    println!(
        "Original ToolHost ran standard Write/Read and returned the handler error over real S0 WS"
    );
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"stop\n")
        .await
        .unwrap();
    assert!(
        timeout(WAIT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    rig.finish().await;
}

#[tokio::test]
async fn paused_socket_never_backpressures_the_pty_or_another_terminal() {
    let rig = Rig::start(false, true).await;
    let terminal = rig.create().await;
    let mut slow = rig
        .open(id(&terminal), "80", "24", None, None)
        .await
        .unwrap();
    attached(&mut slow).await;
    shell(
        &mut slow,
        "head -c 12582912 /dev/zero; printf '\\nstream-drained\\n'; echo ok > drained.txt\r",
    )
    .await;
    let other = rig.create().await;
    let mut healthy = rig.open(id(&other), "80", "24", None, None).await.unwrap();
    attached(&mut healthy).await;
    shell(&mut healthy, "printf 'other-%s\\n' verified\r").await;
    read_until(&mut healthy, b"other-verified\r\n").await;
    timeout(WAIT, async {
        while !rig.workspace.join("drained.txt").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the PTY drains without its old socket consuming bytes");
    let mut replacement = rig
        .open(id(&terminal), "80", "24", None, None)
        .await
        .unwrap();
    let (info, replay) = attached(&mut replacement).await;
    assert_eq!(info["replayed"], true);
    assert!(memchr::memmem::find(&replay, b"stream-drained\r\n").is_some());
    closed(&mut slow, 1013, "slow consumer").await;
    rig.finish().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn gateway_shutdown_hangs_up_the_shell_and_preserves_independent_jobs() {
    let rig = Rig::start(false, true).await;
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
async fn terminal_formats_match_observed_base_when_requested() {
    let Some(path) = std::env::var_os("S6_PTY_BASE_WIRE") else {
        return;
    };
    let cases: Value = serde_json::from_slice(&tokio::fs::read(path).await.unwrap()).unwrap();
    let rig = Rig::start(false, true).await;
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
