use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{
        Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::tungstenite;
use tower::ServiceExt;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result, Shutdown,
    config::{AgentTemplate, ConfigSnapshot, ConfigSource, ModelBinding, ProviderConfig},
    model::{ToolCall, ToolDefinition},
    session::{SessionAccess, SessionResources},
    storage::{FileRef, MediaReader, SessionFiles, SpillStore, SpillWriter},
    tools::{RemoteResult, RemoteWrite, ToolExecutor, ToolHostWriter, ToolHosts, ToolOutput},
};

use super::*;
use crate::tools::{self, Tools, tests::bound_request};

const WAIT: Duration = Duration::from_secs(5);
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x02\x00\x00\x00\x03";

#[derive(Default)]
pub(super) struct Settings(Mutex<Document>);

impl Settings {
    pub(super) fn set(&self, value: Value) {
        *self.0.lock().unwrap() = value.as_object().unwrap().clone();
    }
}

impl ConfigSource for Settings {
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        Ok(Arc::new(Snapshot(self.0.lock().unwrap().clone())))
    }
}

struct Snapshot(Document);

impl ConfigSnapshot for Snapshot {
    fn model(&self, _: &str) -> Result<ModelBinding> {
        unreachable!()
    }
    fn provider(&self, _: &str) -> Result<Arc<ProviderConfig>> {
        unreachable!()
    }
    fn template(&self, _: Option<&str>) -> Result<AgentTemplate> {
        unreachable!()
    }
    fn expand_prompt(&self, _: &str, _: &str) -> Option<String> {
        unreachable!()
    }
    fn effective(&self) -> &Document {
        &self.0
    }
}

struct Sessions {
    root: PathBuf,
    generation: Arc<AtomicU64>,
    checks: AtomicU64,
}

impl Sessions {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            generation: Arc::new(AtomicU64::new(1)),
            checks: AtomicU64::new(0),
        }
    }
}

#[async_trait::async_trait]
impl SessionAccess for Sessions {
    async fn resources(&self, session_id: &str, _: &CancellationToken) -> Result<SessionResources> {
        self.checks.fetch_add(1, Ordering::SeqCst);
        let generation = self.generation.load(Ordering::SeqCst);
        match session_id {
            "no-access" => return Err(err(ErrorKind::Forbidden, "access denied")),
            "timed-out" => return Err(err(ErrorKind::TimedOut, "lookup timed out")),
            "busy" => return Err(err(ErrorKind::Unavailable, "session unavailable")),
            "broken" => return Err(err(ErrorKind::Internal, "private lookup error")),
            "sid" | "alias" | "memory" | "archive" | "workspace-less" | "retarget" => {}
            _ => return Err(err(ErrorKind::NotFound, "unknown session")),
        }
        if session_id == "archive" || generation == 0 {
            return Err(err(ErrorKind::SessionArchived, "session archived"));
        }
        let sid = match session_id {
            "memory" => "memory",
            "retarget" if generation == 2 => "other",
            _ => "sid",
        };
        Ok(SessionResources {
            session_id: sid.into(),
            workspace: (session_id != "workspace-less").then(|| self.root.clone()),
            files: Arc::new(Files {
                root: self.root.join(sid),
                generation,
                current: self.generation.clone(),
                memory_path: sid == "memory",
            }),
        })
    }
}

struct Files {
    root: PathBuf,
    generation: u64,
    current: Arc<AtomicU64>,
    memory_path: bool,
}

impl Files {
    fn ensure_live(&self, cancel: &CancellationToken) -> Result<()> {
        if cancel.is_cancelled() {
            return Err(err(ErrorKind::Cancelled, "cancelled"));
        }
        match self.current.load(Ordering::SeqCst) {
            0 => Err(err(ErrorKind::SessionArchived, "session archived")),
            current if current == self.generation => Ok(()),
            _ => Err(err(ErrorKind::Conflict, "session generation changed")),
        }
    }
}

#[async_trait::async_trait]
impl MediaReader for Files {
    async fn read(&self, id: &str, cancel: &CancellationToken) -> Result<Option<Bytes>> {
        self.ensure_live(cancel)?;
        match tokio::fs::read(self.root.join("media").join(id)).await {
            Ok(data) => Ok(Some(data.into())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(err(ErrorKind::Internal, e.to_string())),
        }
    }
    async fn path(&self, id: &str, cancel: &CancellationToken) -> Result<Option<PathBuf>> {
        self.ensure_live(cancel)?;
        let path = self.root.join("media").join(id);
        if !self.memory_path && tokio::fs::try_exists(&path).await.unwrap() {
            Ok(Some(path))
        } else {
            Ok(None)
        }
    }
}

#[async_trait::async_trait]
impl SessionFiles for Files {
    async fn media_exists(&self, id: &str, cancel: &CancellationToken) -> Result<bool> {
        self.ensure_live(cancel)?;
        Ok(tokio::fs::try_exists(self.root.join("media").join(id))
            .await
            .unwrap())
    }
    async fn write_media(&self, id: &str, bytes: Bytes, cancel: &CancellationToken) -> Result<()> {
        self.ensure_live(cancel)?;
        let dir = self.root.join("media");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join(id), bytes).await.unwrap();
        Ok(())
    }
    async fn write_file(
        &self,
        name: &str,
        bytes: Bytes,
        cancel: &CancellationToken,
    ) -> Result<FileRef> {
        self.ensure_live(cancel)?;
        let dir = self.root.join("files");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join(name);
        tokio::fs::write(&path, &bytes).await.unwrap();
        Ok(FileRef {
            name: name.into(),
            path: (!self.memory_path).then_some(path),
            bytes: bytes.len() as u64,
        })
    }
}

pub(in crate::tools) type Queued = (RemoteWrite, oneshot::Sender<Result<()>>);
pub(in crate::tools) struct Writer(mpsc::Sender<Queued>);

impl ToolHostWriter for Writer {
    fn try_send(&self, write: RemoteWrite) -> Result<oneshot::Receiver<Result<()>>> {
        let (tx, rx) = oneshot::channel();
        self.0
            .try_send((write, tx))
            .map_err(|_| err(ErrorKind::Overloaded, "writer rejected queue admission"))?;
        Ok(rx)
    }
}

pub(in crate::tools) fn channel(capacity: usize) -> (Arc<Writer>, mpsc::Receiver<Queued>) {
    let (tx, rx) = mpsc::channel(capacity);
    (Arc::new(Writer(tx)), rx)
}

fn err(kind: ErrorKind, detail: impl Into<String>) -> GatewayError {
    GatewayError::new(kind, detail)
}

pub(in crate::tools) struct Fixture {
    _dir: tempfile::TempDir,
    settings: Arc<Settings>,
    sessions: Arc<Sessions>,
    host: Arc<Host>,
    pub(in crate::tools) router: Router,
}

struct NoSpillStore;

#[async_trait::async_trait]
impl SpillStore for NoSpillStore {
    async fn open(&self, _: &CancellationToken) -> Result<Box<dyn SpillWriter>> {
        Err(err(
            ErrorKind::Unavailable,
            "no spill store in this test fixture",
        ))
    }
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let sessions = Arc::new(Sessions::new(dir.path().to_owned()));
        let settings = Arc::new(Settings::default());
        let host = Host::new(settings.clone());
        let builtins = Arc::from([ToolDefinition {
            name: "Read".into(),
            namespace: "default".into(),
            llm_name: None,
            description: "Read a file".into(),
            params: vec![],
            strict_args: true,
        }]);
        let router = routes(host.clone(), builtins, sessions.clone(), settings.clone());
        Self {
            _dir: dir,
            settings,
            sessions,
            host,
            router,
        }
    }

    pub(in crate::tools) fn integrated() -> (Self, Arc<Tools>) {
        Self::integrated_with(tools::new)
    }

    pub(in crate::tools) fn integrated_with(
        construct: impl FnOnce(Arc<dyn ConfigSource>, Arc<dyn SpillStore>) -> Result<Arc<Tools>>,
    ) -> (Self, Arc<Tools>) {
        let dir = tempfile::tempdir().unwrap();
        let sessions = Arc::new(Sessions::new(dir.path().to_owned()));
        let settings = Arc::new(Settings::default());
        let tools = construct(settings.clone(), Arc::new(NoSpillStore)).unwrap();
        let router = tools::routes(tools.clone(), sessions.clone());
        (
            Self {
                _dir: dir,
                settings,
                sessions,
                host: tools.host.clone(),
                router,
            },
            tools,
        )
    }

    pub(in crate::tools) fn configure(&self, value: Value) {
        self.settings.set(value);
    }

    pub(in crate::tools) fn workspace(&self) -> &std::path::Path {
        &self.sessions.root
    }
}

pub(in crate::tools) fn request(method: &str, uri: &str, body: impl Into<Body>) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(body.into())
        .unwrap()
}

pub(in crate::tools) fn registration(client: Option<&str>, specs: Value) -> Request<Body> {
    let mut request = request("POST", "/api/tools/register", specs.to_string());
    request
        .headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    if let Some(client) = client {
        request
            .headers_mut()
            .insert("x-client-id", client.parse().unwrap());
    }
    request
}

pub(in crate::tools) async fn response(router: &Router, req: Request<Body>) -> Response {
    router.clone().oneshot(req).await.unwrap()
}

pub(in crate::tools) async fn json_response(
    router: &Router,
    req: Request<Body>,
    expected: u16,
) -> Value {
    let response = response(router, req).await;
    let status = response.status();
    let data = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let value: Value =
        serde_json::from_slice(&data).unwrap_or_else(|_| panic!("{status} with {data:?}"));
    assert_eq!(status.as_u16(), expected, "{value}");
    value
}

async fn add(router: &Router, client: &str, name: &str) {
    let reply = json_response(
        router,
        registration(Some(client), json!({"tools": [{"name": name}]})),
        200,
    )
    .await;
    assert_eq!(
        reply,
        json!({"ok": true, "registered": [format!("{client}.{name}")]})
    );
}

fn invoke(
    host: &Arc<Host>,
    reference: &str,
    cancel: CancellationToken,
) -> JoinHandle<Result<ToolOutput>> {
    let host = host.clone();
    let definition = host.resolve(reference).unwrap();
    tokio::spawn(async move { host.execute(&definition, tool_call(), cancel).await })
}

fn invoke_integrated(
    tools: &Arc<Tools>,
    reference: &str,
    cancel: CancellationToken,
) -> JoinHandle<Result<ToolOutput>> {
    let request = bound_request(
        tools,
        reference,
        Value::Object(tool_call().arguments.clone()),
    );
    let tools = tools.clone();
    tokio::spawn(async move { tools.execute(request, cancel).await })
}

fn tool_call() -> ToolCall {
    ToolCall {
        id: "provider-id".into(),
        name: "model-visible-name".into(),
        arguments: json!({"text": "你好", "nested": {"n": null}})
            .as_object()
            .unwrap()
            .clone(),
        arguments_error: None,
    }
}

pub(in crate::tools) async fn finish(call: JoinHandle<Result<ToolOutput>>) -> Result<ToolOutput> {
    timeout(WAIT, call).await.unwrap().unwrap()
}
pub(in crate::tools) async fn queued(rx: &mut mpsc::Receiver<Queued>) -> Queued {
    timeout(WAIT, rx.recv()).await.unwrap().unwrap()
}

pub(in crate::tools) fn reply(write: &RemoteWrite, result: &str, is_error: bool) -> RemoteResult {
    RemoteResult {
        call_id: write.call.call_id.clone(),
        result: result.into(),
        is_error,
    }
}

#[tokio::test]
async fn registration_is_atomic_and_llm_names_conflict_only_in_selection() {
    let f = Fixture::new();
    let (writer, _rx) = channel(4);
    assert_eq!(
        f.host.attach("default", writer.clone()).unwrap_err().kind,
        ErrorKind::InvalidInput
    );
    let long_id = "x".repeat(257);
    let long_connection = f.host.attach_connection(&long_id, writer.clone()).unwrap();
    add(&f.router, &long_id, "Echo").await;
    assert_eq!(
        f.host
            .resolve(&format!("{long_id}.Echo"))
            .unwrap()
            .namespace,
        long_id
    );
    drop(long_connection);
    assert!(f.host.resolve(&format!("{long_id}.Echo")).is_err());
    let _connection = f
        .host
        .attach_connection("org.team", writer.clone())
        .unwrap();
    assert_eq!(
        f.host.attach("org.team", writer.clone()).unwrap_err().kind,
        ErrorKind::Conflict
    );
    f.host.attach("other", writer).unwrap();
    let specs = json!({"tools": [
        {"name": "Read"},
        {"name": "读取", "llm_name": "Custom", "description": "explicit", "params": [
            {"name": "arg", "type": "array", "required": "yes", "items": {"type": "object"}},
            {"name": "mode", "type": "string", "default": "fast", "enum": ["fast", "slow"]},
            {"name": "flag", "type": "boolean", "required": 0, "default": false}
        ]}
    ]});
    let registered = json_response(
        &f.router,
        registration(Some("org.team"), specs.clone()),
        200,
    )
    .await;
    assert_eq!(
        registered,
        json!({"ok":true,"registered":["org.team.Read", "org.team.读取"]})
    );
    let tool = f.host.resolve("org.team.读取").unwrap();
    assert_eq!(
        tool.params[0],
        json!({"name":"arg","type":"array","description":"","default":null,
        "required":true,"enum":null,"items":{"type":"object"}})
        .as_object()
        .unwrap()
        .clone()
    );
    assert_eq!(tool.params[1]["default"], "fast");
    assert_eq!(tool.params[2]["required"], false);
    assert_eq!(
        f.host.resolve("Read").unwrap_err().kind,
        ErrorKind::NotFound
    );
    add(&f.router, "other", "Read").await;
    let list = json_response(&f.router, request("GET", "/api/tools", Body::empty()), 200).await;
    let refs: Vec<_> = list["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["ref"].as_str().unwrap())
        .collect();
    assert_eq!(
        refs,
        ["Read", "org.team.Read", "org.team.读取", "other.Read"]
    );
    assert_eq!(list["tools"][2]["llm_name"], "Custom");
    let remote = f.host.remote_definitions();
    assert!(validate_selection(&remote[..2]).is_ok());
    assert!(
        validate_selection(&remote)
            .unwrap_err()
            .detail
            .contains("org.team.Read and other.Read")
    );
    let duplicate = json_response(
        &f.router,
        registration(
            Some("org.team"),
            json!({ "tools": [
        {"name":"New"}, {"name":"New"} ] }),
        ),
        400,
    )
    .await;
    assert_eq!(
        duplicate["detail"],
        "duplicate tool names in request: ['New']"
    );
    let existing = json_response(
        &f.router,
        registration(
            Some("org.team"),
            json!({ "tools": [
        {"name":"New"}, {"name":"Read"} ] }),
        ),
        400,
    )
    .await;
    assert_eq!(
        existing["detail"],
        "Tool 'Read' already registered in namespace 'org.team'"
    );
    assert!(f.host.resolve("org.team.New").is_err());
    assert_eq!(
        json_response(&f.router, registration(None, specs.clone()), 400).await["detail"],
        "missing X-Client-Id header"
    );
    assert_eq!(
        json_response(&f.router, registration(Some("missing"), specs), 400).await["detail"],
        "client 'missing' has no active WebSocket connection"
    );
    assert_eq!(
        json_response(
            &f.router,
            request("DELETE", "/api/tools", Body::empty()),
            405
        )
        .await["error"],
        "method_not_allowed"
    );
    f.host.detach("other", "gone");
    assert!(f.host.resolve("other.Read").is_err());
}

#[tokio::test]
async fn registration_validates_input_and_accepts_large_schemas() {
    let f = Fixture::new();
    let (writer, _rx) = channel(2);
    f.host.attach("host", writer).unwrap();
    for (body, detail) in [
        (json!(null), "valid dictionary"),
        (json!({}), "Field required"),
        (json!({"tools": {}}), "valid list"),
        (json!({"tools":[{"name": 7}]}), "valid string"),
        (json!({"tools":[{"name": ""}]}), "must not be empty"),
        (
            json!({"tools":[{"name": " X"}]}),
            "leading/trailing whitespace",
        ),
        (json!({"tools":[{"name": "a.b"}]}), "must not contain '.'"),
        (
            json!({"tools":[{"name": "a b"}]}),
            "effective LLM-visible name",
        ),
        (
            json!({"tools":[{"name": "a", "llm_name":""}]}),
            "llm_name must match",
        ),
        (
            json!({"tools":[{"name": "a", "params":null}]}),
            "valid list",
        ),
        (
            json!({"tools":[{"name": "a", "params":[{"name":"p"}]}]}),
            "Field required",
        ),
        (
            json!({"tools":[{"name": "a", "params":[{"name":"p","type":"date"}]}]}),
            "Input should be 'string'",
        ),
        (
            json!({"tools":[{"name": "a", "params":[{"name":"p","type":"array","items":"date"}]}]}),
            "valid dictionary",
        ),
        (
            json!({"tools":[{"name": "a", "params":[{"name":"p","type":"string","enum":[1]}]}]}),
            "valid string",
        ),
        (
            json!({"tools":[{"name": "a", "params":[{"name":"p","type":"array","required":"?"}]}]}),
            "valid boolean",
        ),
    ] {
        let e = json_response(&f.router, registration(Some("host"), body), 422).await;
        assert_eq!(e["error"], "validation_error");
        assert!(e["detail"].as_str().unwrap().contains(detail), "{e}");
        assert!(f.host.remote_definitions().is_empty());
    }
    for (raw, mime, detail) in [
        ("", "application/json", "Field required"),
        ("{", "application/json", "JSON decode error"),
        (
            "{}",
            "text/plain",
            "Input should be a valid dictionary or object to extract fields from",
        ),
    ] {
        let mut req = request("POST", "/api/tools/register", raw);
        req.headers_mut()
            .insert("x-client-id", "host".parse().unwrap());
        req.headers_mut()
            .insert("content-type", mime.parse().unwrap());
        assert_eq!(json_response(&f.router, req, 422).await["detail"], detail);
    }
    let large = "x".repeat(170_000);
    let add = |name| {
        registration(
            Some("host"),
            json!({"tools":[{"name": name, "description": large}]}),
        )
    };
    json_response(&f.router, add("A"), 200).await;
    json_response(&f.router, add("B"), 200).await;
    assert_eq!(f.host.resolve("host.B").unwrap().description, large);
    let definitions: Vec<_> = (0..129).map(|n| json!({"name": format!("T{n}")})).collect();
    let registered = json_response(
        &f.router,
        registration(Some("host"), json!({"tools": definitions})),
        200,
    )
    .await;
    assert_eq!(registered["registered"].as_array().unwrap().len(), 129);
    let big = "x".repeat(300_000);
    let accepted = registration(
        Some("host"),
        json!({"tools":[{"name":"Big","description":big}]}),
    );
    assert_eq!(
        json_response(&f.router, accepted, 200).await["registered"],
        json!(["host.Big"])
    );
    assert_eq!(f.host.resolve("host.Big").unwrap().description, big);
}

#[tokio::test]
async fn actual_receipt_and_matching_connection_are_both_required() {
    let f = Fixture::new();
    let (writer, mut rx) = channel(4);
    f.host.attach("host", writer.clone()).unwrap();
    f.host.attach("foreign", writer).unwrap();
    add(&f.router, "host", "Echo").await;

    let call = invoke(&f.host, "host.Echo", CancellationToken::new());
    let (write, receipt) = queued(&mut rx).await;
    assert_eq!(write.call.name, "Echo");
    assert_eq!(write.call.arguments, tool_call().arguments);
    assert_eq!(write.call.call_id.len(), 32);
    assert!(
        f.host
            .complete("foreign", reply(&write, "wrong", false))
            .is_err()
    );
    f.host
        .complete("host", reply(&write, "good", false))
        .unwrap();
    assert!(
        f.host
            .complete("host", reply(&write, "duplicate", false))
            .is_err()
    );
    assert!(!call.is_finished());
    receipt.send(Ok(())).unwrap();
    let result = finish(call).await.unwrap();
    assert!(result.success);
    assert_eq!(result.content, "good");
    assert!(write.cancel.is_cancelled());

    for (text, expected) in [
        ("handler failed", "handler failed"),
        ("", "remote tool error"),
    ] {
        let call = invoke(&f.host, "host.Echo", CancellationToken::new());
        let (write, receipt) = queued(&mut rx).await;
        receipt.send(Ok(())).unwrap();
        f.host.complete("host", reply(&write, text, true)).unwrap();
        let result = finish(call).await.unwrap();
        assert!(!result.success);
        assert_eq!(result.content, expected);
    }
}

#[tokio::test]
async fn write_failure_receipt_loss_cancel_and_drop_settle_pending() {
    let f = Fixture::new();
    let (writer, mut rx) = channel(1);
    f.host.attach("host", writer).unwrap();
    add(&f.router, "host", "Echo").await;
    for failed_write in [true, false] {
        let call = invoke(&f.host, "host.Echo", CancellationToken::new());
        let (write, receipt) = queued(&mut rx).await;
        f.host
            .complete("host", reply(&write, "unconfirmed", false))
            .unwrap();
        let expected = if failed_write {
            receipt
                .send(Err(err(ErrorKind::Unavailable, "socket error")))
                .unwrap();
            "socket error"
        } else {
            drop(receipt);
            "receipt lost"
        };
        let result = finish(call).await.unwrap();
        assert!(!result.success && result.content.contains(expected));
        assert!(write.cancel.is_cancelled());
        assert!(
            f.host
                .complete("host", reply(&write, "late", false))
                .is_err()
        );
    }
    let cancel = CancellationToken::new();
    let call = invoke(&f.host, "host.Echo", cancel.clone());
    let (write, _receipt) = queued(&mut rx).await;
    cancel.cancel();
    assert_eq!(finish(call).await.err().unwrap().kind, ErrorKind::Cancelled);
    assert!(write.check_active().is_err());
    assert!(
        f.host
            .complete("host", reply(&write, "late", false))
            .is_err()
    );
    let call = invoke(&f.host, "host.Echo", CancellationToken::new());
    let (write, receipt) = queued(&mut rx).await;
    receipt.send(Ok(())).unwrap();
    call.abort();
    assert!(call.await.err().unwrap().is_cancelled());
    assert!(write.check_active().is_err());
    assert!(
        f.host
            .complete("host", reply(&write, "late", false))
            .is_err()
    );

    let blocker = invoke(&f.host, "host.Echo", CancellationToken::new());
    timeout(WAIT, async {
        while rx.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let result = finish(invoke(&f.host, "host.Echo", CancellationToken::new()))
        .await
        .unwrap();
    assert!(!result.success && result.content.contains("queue admission"));
    let (write, receipt) = queued(&mut rx).await;
    f.host.detach("host", "peer closed");
    drop(receipt);
    let result = finish(blocker).await.unwrap();
    assert!(!result.success && result.content.contains("aborted: peer closed"));
    assert!(write.check_active().is_err());
    assert!(f.host.resolve("host.Echo").is_err());
}

#[tokio::test]
async fn deadlines_cover_queued_writes_and_late_results_even_after_reload() {
    let f = Fixture::new();
    let (writer, mut rx) = channel(4);
    f.host.attach("host", writer).unwrap();
    add(&f.router, "host", "Echo").await;
    f.settings
        .set(json!({"gateway": {"remote_tool_timeout":0}}));
    let timed = finish(invoke(&f.host, "host.Echo", CancellationToken::new()))
        .await
        .unwrap();
    assert!(!timed.success && timed.content.contains("timed out after 0s"));
    assert!(rx.is_empty());

    for confirm_write in [false, true] {
        f.settings
            .set(json!({"gateway":{"remote_tool_timeout":0.04}}));
        let call = invoke(&f.host, "host.Echo", CancellationToken::new());
        let (write, receipt) = queued(&mut rx).await;
        let hold_receipt = if confirm_write {
            receipt.send(Ok(())).unwrap();
            None
        } else {
            Some(receipt)
        };
        f.settings
            .set(json!({"gateway":{"remote_tool_timeout":90}}));
        let timed = finish(call).await.unwrap();
        assert!(!timed.success && timed.content.contains("timed out"));
        assert!(write.check_active().is_err());
        assert!(
            f.host
                .complete("host", reply(&write, "late", false))
                .is_err()
        );
        drop(hold_receipt);
    }
    let call = invoke(&f.host, "host.Echo", CancellationToken::new());
    let (_write, _receipt) = queued(&mut rx).await;
    timeout(WAIT, f.host.shutdown()).await.unwrap().unwrap();
    assert!(
        finish(call)
            .await
            .unwrap()
            .content
            .contains("gateway shutting down")
    );
    assert!(f.host.remote_definitions().is_empty());
    assert_eq!(
        f.host.attach("later", channel(1).0).unwrap_err().kind,
        ErrorKind::Unavailable
    );
    f.host.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconnected_host_isolated_from_stale_execution_cleanup_and_registration() {
    let f = Fixture::new();
    let (writer, mut first_rx) = channel(4);
    let first = f.host.attach_connection("host", writer).unwrap();
    add(&f.router, "host", "Echo").await;
    let old_definition = f.host.resolve("host.Echo").unwrap();
    let old_call = invoke(&f.host, "host.Echo", CancellationToken::new());
    let (old_write, _old_receipt) = queued(&mut first_rx).await;
    let (seen_tx, seen) = oneshot::channel();
    let (body_tx, body_rx) = oneshot::channel();
    let body = Body::from_stream(async_stream::stream! {
        seen_tx.send(()).unwrap();
        yield Ok::<_, std::io::Error>(body_rx.await.unwrap());
    });
    let mut request = registration(Some("host"), Value::Null);
    *request.body_mut() = body;
    let inflight_registration = tokio::spawn(f.router.clone().oneshot(request));
    timeout(WAIT, seen).await.unwrap().unwrap();
    f.host.detach("host", "first connection closed");

    let (writer, mut second_rx) = channel(4);
    let second = f.host.attach_connection("host", writer).unwrap();
    body_tx
        .send(Bytes::from_static(b"{\"tools\":[{\"name\":\"Late\"}]}"))
        .unwrap();
    assert_eq!(
        timeout(WAIT, inflight_registration)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .status(),
        400
    );
    assert!(f.host.resolve("host.Late").is_err());
    assert!(!finish(old_call).await.unwrap().success);
    assert!(old_write.cancel.is_cancelled());
    let stale = f
        .host
        .execute(&old_definition, tool_call(), CancellationToken::new())
        .await
        .unwrap();
    assert!(!stale.success && stale.content.contains("no longer registered"));
    add(&f.router, "host", "Echo").await;
    let next = invoke(&f.host, "host.Echo", CancellationToken::new());
    let (write, receipt) = queued(&mut second_rx).await;
    assert!(first.complete(reply(&write, "stale", false)).is_err());
    first.detach("stale cleanup");
    receipt.send(Ok(())).unwrap();
    second
        .complete(reply(&write, "new generation", false))
        .unwrap();
    assert_eq!(finish(next).await.unwrap().content, "new generation");
    drop(second);
    assert!(
        f.host
            .execute(&old_definition, tool_call(), CancellationToken::new())
            .await
            .unwrap()
            .content
            .contains("not connected")
    );
    let (writer, mut third_rx) = channel(4);
    let third = f.host.attach_connection("host", writer).unwrap();
    json_response(
        &f.router,
        registration(
            Some("host"),
            json!({"tools":[{"name":"Echo","description":"new schema"}]}),
        ),
        200,
    )
    .await;
    let changed = f
        .host
        .execute(&old_definition, tool_call(), CancellationToken::new())
        .await
        .unwrap();
    assert!(!changed.success && changed.content.contains("no longer registered"));
    assert!(third_rx.is_empty());
    let rebound = invoke(&f.host, "host.Echo", CancellationToken::new());
    let (write, receipt) = queued(&mut third_rx).await;
    receipt.send(Ok(())).unwrap();
    third.complete(reply(&write, "rebound", false)).unwrap();
    assert!(finish(rebound).await.unwrap().success);
}

pub(super) fn uri(path: &str, fields: &[(&str, &str)]) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.extend_pairs(fields.iter().copied());
    format!("{path}?{}", query.finish())
}

#[tokio::test]
async fn workspace_uses_real_paths_links_and_pagination() {
    let f = Fixture::new();
    let base = &f.sessions.root;
    std::fs::create_dir(base.join("Dir")).unwrap();
    for name in ["alpha.md", "É.txt", "ß.txt", "ss.txt"] {
        std::fs::write(base.join(name), "payload").unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};
        symlink("alpha.md", base.join("link.md")).unwrap();
        symlink("missing", base.join("dangling")).unwrap();
        symlink("loop", base.join("loop")).unwrap();
        std::fs::write(base.join(std::ffi::OsStr::from_bytes(b"\xff")), "skip").unwrap();
        nix::unistd::mkfifo(&base.join("pipe"), nix::sys::stat::Mode::S_IRWXU).unwrap();
    }
    let roots = json_response(
        &f.router,
        request("GET", "/api/workspace/roots", Body::empty()),
        200,
    )
    .await;
    assert!(
        roots["roots"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "cwd")
    );
    let listing = |offset, limit| {
        uri(
            "/api/workspace/list",
            &[
                ("path", base.to_str().unwrap()),
                ("offset", offset),
                ("limit", limit),
            ],
        )
    };
    let whole = json_response(
        &f.router,
        request("GET", &listing("0", "100"), Body::empty()),
        200,
    )
    .await;
    let entries = whole["entries"].as_array().unwrap();
    assert_eq!(entries[0]["type"], "dir");
    let names = entries
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(
        names.iter().position(|n| *n == "ss.txt").unwrap()
            < names.iter().position(|n| *n == "ß.txt").unwrap()
    );
    let page = json_response(
        &f.router,
        request("GET", &listing("1", "2"), Body::empty()),
        200,
    )
    .await;
    assert_eq!(page["next_offset"], 3);
    assert_eq!(page["entries"].as_array().unwrap(), &entries[1..3]);
    let empty = json_response(
        &f.router,
        request("GET", &listing("900", "2"), Body::empty()),
        200,
    )
    .await;
    assert_eq!(empty["entries"], json!([]));
    assert_eq!(empty["total"], entries.len());
    assert_eq!(empty["next_offset"], Value::Null);
    for (offset, limit, detail) in [
        ("-1", "5", "greater than"),
        ("0", "1001", "less than"),
        ("x", "0", "valid integer"),
    ] {
        assert!(
            json_response(
                &f.router,
                request("GET", &listing(offset, limit), Body::empty()),
                422
            )
            .await["detail"]
                .as_str()
                .unwrap()
                .contains(detail)
        );
    }
    let stat = |path: &str| uri("/api/workspace/stat", &[("path", path)]);
    let normalized = stat(&format!("{}/Dir/../alpha.md", base.display()));
    let alpha = json_response(&f.router, request("GET", &normalized, Body::empty()), 200).await;
    assert_eq!(alpha["type"], "file");
    assert_eq!(alpha["size"], 7);
    assert_eq!(alpha["mime"], "text/markdown");
    assert_eq!(alpha["path"], base.join("alpha.md").to_str().unwrap());
    for (path, status, detail) in [
        ("relative".into(), 400, "path must be absolute"),
        ("/bad\0name".into(), 400, "NUL byte"),
        (
            base.join("gone").display().to_string(),
            404,
            "no such entry",
        ),
    ] {
        assert!(
            json_response(
                &f.router,
                request("GET", &stat(&path), Body::empty()),
                status
            )
            .await["detail"]
                .as_str()
                .unwrap()
                .contains(detail)
        );
    }
    assert_eq!(
        json_response(
            &f.router,
            request("GET", "/api/workspace/list", Body::empty()),
            422
        )
        .await["detail"],
        "Field required"
    );
    let not_dir = uri(
        "/api/workspace/list",
        &[("path", base.join("alpha.md").to_str().unwrap())],
    );
    assert!(
        json_response(&f.router, request("GET", &not_dir, Body::empty()), 400).await["detail"]
            .as_str()
            .unwrap()
            .contains("not a directory")
    );
    #[cfg(unix)]
    {
        for (name, target, is_broken) in [
            ("link.md", "alpha.md", false),
            ("dangling", "missing", true),
            ("loop", "loop", true),
        ] {
            let item = json_response(
                &f.router,
                request(
                    "GET",
                    &stat(base.join(name).to_str().unwrap()),
                    Body::empty(),
                ),
                200,
            )
            .await;
            assert_eq!(item["type"], "symlink");
            assert_eq!(item["symlink_target"], target);
            assert_eq!(item["broken"], is_broken);
        }
        let pipe = base.join("pipe");
        assert_eq!(
            json_response(
                &f.router,
                request("GET", &stat(pipe.to_str().unwrap()), Body::empty()),
                200
            )
            .await["type"],
            "other"
        );
        let read = uri("/api/workspace/read", &[("path", pipe.to_str().unwrap())]);
        let rejected = timeout(
            WAIT,
            json_response(&f.router, request("GET", &read, Body::empty()), 400),
        )
        .await
        .unwrap();
        assert!(
            rejected["detail"]
                .as_str()
                .unwrap()
                .contains("not a regular file")
        );
    }
}

#[tokio::test]
async fn workspace_read_range_and_security_headers_with_real_file_descriptor() {
    let f = Fixture::new();
    let path = f.sessions.root.join("sp ace.html");
    std::fs::write(&path, "0123456789").unwrap();
    let uri = uri("/api/workspace/read", &[("path", path.to_str().unwrap())]);
    let get = |method, range, if_range| {
        let mut req = request(method, &uri, Body::empty());
        if let Some(range) = range {
            req.headers_mut().insert("range", range);
        }
        if let Some(if_range) = if_range {
            req.headers_mut().insert("if-range", if_range);
        }
        req
    };
    let r = response(&f.router, get("GET", None, None)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "text/html; charset=utf-8");
    assert_eq!(r.headers()["content-security-policy"], "sandbox");
    assert_eq!(r.headers()["x-content-type-options"], "nosniff");
    assert_eq!(
        r.headers()["content-disposition"],
        "inline; filename*=utf-8''sp%20ace.html"
    );
    let etag = r.headers()["etag"].clone();
    let modified = r.headers()["last-modified"].clone();
    let preserved = f.sessions.root.join("renamed");
    std::fs::rename(&path, &preserved).unwrap();
    std::fs::write(&path, "replace").unwrap();
    assert_eq!(to_bytes(r.into_body(), 100).await.unwrap(), "0123456789");
    std::fs::rename(preserved, path).unwrap();

    for (range, tag, expected, content_range, body) in [
        ("bytes=2-4", Some(etag), 206, "bytes 2-4/10", "234"),
        ("bytes=7-", Some(modified), 206, "bytes 7-9/10", "789"),
        ("bytes=-3", None, 206, "bytes 7-9/10", "789"),
        ("bytes=0-1,2-3", None, 206, "bytes 0-3/10", "0123"),
        ("bytes=10-", None, 416, "bytes */10", ""),
        ("bytes=-0", None, 416, "bytes */10", ""),
        (
            "bytes=0-1",
            Some("old".parse().unwrap()),
            200,
            "",
            "0123456789",
        ),
        ("units=0-1", None, 400, "", "Only support bytes range"),
        (
            "bytes=nope",
            None,
            400,
            "",
            "Range header: range must be requested",
        ),
        (
            "bytes=5-2",
            None,
            400,
            "",
            "Range header: start must be less than end",
        ),
    ] {
        let r = response(&f.router, get("GET", Some(range.parse().unwrap()), tag)).await;
        assert_eq!(r.status().as_u16(), expected, "{range}");
        assert_eq!(
            r.headers()
                .get("content-range")
                .map(|v| v.to_str().unwrap())
                .unwrap_or(""),
            content_range
        );
        assert_eq!(to_bytes(r.into_body(), 100).await.unwrap(), body);
    }
    let repeated = format!("bytes={}", ["2-4"; 17].join(","));
    let r = response(&f.router, get("GET", Some(repeated.parse().unwrap()), None)).await;
    assert_eq!(r.status(), 206);
    assert_eq!(r.headers()["content-range"], "bytes 2-4/10");
    let r = response(
        &f.router,
        get(
            "GET",
            Some("bytes=18446744073709551616-".parse().unwrap()),
            None,
        ),
    )
    .await;
    assert_eq!(r.status(), 416);
    let r = response(
        &f.router,
        get("HEAD", Some("bytes=2-4".parse().unwrap()), None),
    )
    .await;
    assert_eq!(r.status(), 206);
    assert_eq!(r.headers()["content-length"], "3");
    assert!(to_bytes(r.into_body(), 100).await.unwrap().is_empty());
    let r = response(
        &f.router,
        get("GET", Some("bytes=0-1,8-9".parse().unwrap()), None),
    )
    .await;
    let content_type = r.headers()["content-type"].to_str().unwrap();
    let boundary = content_type
        .strip_prefix("multipart/byteranges; boundary=")
        .unwrap()
        .to_owned();
    assert_eq!(r.headers().get_all("content-type").iter().count(), 1);
    assert_eq!(boundary.len(), 26);
    let len: usize = r.headers()["content-length"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    let body = to_bytes(r.into_body(), 1000).await.unwrap();
    assert_eq!(body.len(), len);
    let part = |start, end, data| {
        format!(
            "--{boundary}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Range: bytes {start}-{end}/10\r\n\r\n{data}\r\n"
        )
    };
    assert_eq!(
        body,
        format!("{}{}--{boundary}--", part(0, 1, "01"), part(8, 9, "89"))
    );
}

#[tokio::test]
async fn uploads_reject_before_body_and_recheck_config_and_generation() {
    let f = Fixture::new();
    f.settings
        .set(json!({"files":{"max_bytes":8},"images":{"max_bytes":24,"max_edge":3}}));
    let never_poll = || {
        Body::from_stream(futures_util::stream::poll_fn(
            |_| -> std::task::Poll<Option<std::io::Result<Bytes>>> {
                panic!("rejected upload polled the body")
            },
        ))
    };
    for (path, status, detail) in [
        (
            "/api/session/files?session_id=missing&name=..",
            404,
            "session not found",
        ),
        (
            "/api/session/media?session_id=archive",
            404,
            "session archived",
        ),
        (
            "/api/session/files?session_id=sid",
            400,
            "file name is required",
        ),
        (
            "/api/session/files?session_id=sid&name=..",
            400,
            "invalid file name",
        ),
        (
            "/api/session/files?session_id=sid&name=ok",
            400,
            "file too large",
        ),
        ("/api/session/media?session_id=sid", 400, "image too large"),
    ] {
        let mut req = request("POST", path, never_poll());
        req.headers_mut()
            .insert("content-length", "28".parse().unwrap());
        let value = json_response(&f.router, req, status).await;
        assert!(value["detail"].as_str().unwrap().contains(detail));
        if detail == "session archived" {
            assert_eq!(value["error"], "session_archived");
        }
    }
    let file_uri = "/api/session/files?session_id=alias&name=notes.txt";
    let no_declared_len = Body::from_stream(futures_util::stream::iter([
        Ok::<_, std::io::Error>(Bytes::from_static(b"1234567")),
        Ok(Bytes::from_static(b"890")),
    ]));
    let invalid = json_response(&f.router, request("POST", file_uri, no_declared_len), 400).await;
    assert_eq!(
        invalid["detail"],
        "file too large: 10 bytes exceeds the 8 bytes per-file limit (config files.max_bytes)"
    );
    assert!(!f.sessions.root.join("sid").exists());
    for generation in [0, 2, 1] {
        f.sessions.generation.store(1, Ordering::SeqCst);
        let generation_handle = f.sessions.generation.clone();
        let settings = f.settings.clone();
        let body = Body::from_stream(async_stream::stream! {
            if generation == 1 { settings.set(json!({"files":{"max_bytes":2}})); }
            generation_handle.store(generation, Ordering::SeqCst);
            yield Ok::<_, std::io::Error>(Bytes::from_static(b"notes"));
        });
        let status = match generation {
            0 => 404,
            2 => 409,
            _ => 400,
        };
        json_response(&f.router, request("POST", file_uri, body), status).await;
    }
    assert!(!f.sessions.root.join("sid").exists());
    f.settings.set(json!({}));
    let uploaded = json_response(&f.router, request("POST", file_uri, "notes"), 200).await;
    assert_eq!(uploaded["file"]["name"], "notes.txt");
    assert_eq!(uploaded["file"]["bytes"], 5);
    let path = f.sessions.root.join("sid/files/notes.txt");
    assert_eq!(uploaded["file"]["path"], path.to_str().unwrap());
    assert_eq!(tokio::fs::read(path).await.unwrap(), b"notes");
    let memory = json_response(
        &f.router,
        request(
            "POST",
            "/api/session/files?session_id=memory&name=notes.txt",
            "hello",
        ),
        200,
    )
    .await;
    assert_eq!(memory["file"]["path"], Value::Null);
    let empty = json_response(&f.router, request("POST", file_uri, Body::empty()), 400).await;
    assert_eq!(empty["detail"], "empty request body: expected file bytes");
}

#[tokio::test]
async fn media_upload_facts_and_get_bytes_preserve_wire_contract() {
    let f = Fixture::new();
    let upload = "/api/session/media?session_id=alias";
    let value = json_response(
        &f.router,
        request("POST", upload, Bytes::from_static(PNG)),
        200,
    )
    .await;
    let reference = &value["media"];
    let id = reference["id"].as_str().unwrap();
    assert_eq!(
        reference,
        &json!({"id": id, "mime": "image/png", "width": 2, "height": 3, "bytes": 24, "name": null})
    );
    assert_eq!(
        tokio::fs::read(f.sessions.root.join("sid/media").join(id))
            .await
            .unwrap(),
        PNG
    );
    let read = uri(
        "/api/session/media",
        &[("session_id", "sid"), ("media_id", id)],
    );
    let r = response(&f.router, request("GET", &read, Body::empty())).await;
    assert_eq!(r.headers()["content-type"], "image/png");
    assert_eq!(r.headers()["etag"], format!("\"{id}\""));
    assert_eq!(
        r.headers()["cache-control"],
        "private, max-age=31536000, immutable"
    );
    assert_eq!(r.headers()["x-content-type-options"], "nosniff");
    assert_eq!(to_bytes(r.into_body(), 1024).await.unwrap(), PNG);
    let media_path = f.sessions.root.join("sid/media").join(id);
    tokio::fs::write(media_path, b"old opaque bytes")
        .await
        .unwrap();
    let r = response(&f.router, request("GET", &read, Body::empty())).await;
    assert_eq!(r.headers()["content-type"], "application/octet-stream");
    assert_eq!(
        to_bytes(r.into_body(), 1024).await.unwrap(),
        "old opaque bytes"
    );
    for (sid, id, detail) in [
        ("unknown", "..", "session not found"),
        ("sid", "..", "media not found"),
        ("memory", id, "media not found"),
        ("archive", id, "session archived"),
    ] {
        let read = uri(
            "/api/session/media",
            &[("session_id", sid), ("media_id", id)],
        );
        assert_eq!(
            json_response(&f.router, request("GET", &read, Body::empty()), 404).await["detail"],
            detail
        );
    }
    f.settings.set(json!({"images":{"max_edge":2}}));
    let err = json_response(
        &f.router,
        request("POST", upload, Bytes::from_static(PNG)),
        400,
    )
    .await;
    assert_eq!(
        err["detail"],
        "image too large in pixels: 2x3 exceeds the 2 px long-edge limit (config images.max_edge)"
    );
    f.settings.set(json!({}));
    let oversized_name = uri(
        "/api/session/media",
        &[("session_id", "sid"), ("name", &"图".repeat(256))],
    );
    let err = json_response(
        &f.router,
        request("POST", &oversized_name, Bytes::from_static(PNG)),
        400,
    )
    .await;
    assert!(err["detail"].as_str().unwrap().contains("256 characters"));
    for (bytes, detail) in [
        (b"".as_slice(), "empty request body"),
        (b"abc".as_slice(), "not a supported image"),
        (&PNG[..8], "cannot read png image dimensions"),
        (
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\x04CgBI".as_slice(),
            "Apple CgBI PNG variant",
        ),
    ] {
        let value = json_response(
            &f.router,
            request("POST", upload, Bytes::copy_from_slice(bytes)),
            400,
        )
        .await;
        assert!(
            value["detail"].as_str().unwrap().contains(detail),
            "{value}"
        );
    }
}

#[test]
fn reads_image_headers_without_decoding_pixels() {
    let gif = b"GIF89a\x02\x00\x03\x00";
    let jpeg = b"\xff\xd8\xff\xff\xe0\x00\x03a\xff\xd0\xff\xc2\x00\x07\x08\x00\x03\x00\x02";
    let vp8 =
        b"RIFF\x00\x00\x00\x00WEBPVP8 \x00\x00\x00\x00\x00\x00\x00\x9d\x01\x2a\x02\x00\x03\x00";
    let vp8l = b"RIFF\x00\x00\x00\x00WEBPVP8L\x00\x00\x00\x00\x2f\x01\x80\x00\x00";
    let vp8x =
        b"RIFF\x00\x00\x00\x00WEBPVP8X\x00\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x02\x00\x00";
    for (data, mime) in [
        (gif.as_slice(), "image/gif"),
        (jpeg.as_slice(), "image/jpeg"),
        (vp8.as_slice(), "image/webp"),
        (vp8l.as_slice(), "image/webp"),
        (vp8x.as_slice(), "image/webp"),
    ] {
        let reference = media::upload_ref(data, Some("".into()), 3).unwrap();
        assert_eq!(
            (
                reference.width,
                reference.height,
                reference.mime.as_str(),
                reference.name
            ),
            (2, 3, mime, None)
        );
        assert!(media::upload_ref(&data[..data.len() - 1], None, 3).is_err());
    }
    for invalid in [
        b"\xff\xd8\xff\xda".as_slice(),
        b"\xff\xd8\xff\xe0\x00\x01a".as_slice(),
        b"GIF87a\x00\x00\x03\x00".as_slice(),
    ] {
        assert!(media::upload_ref(invalid, None, 3).is_err());
    }
}

#[derive(Clone)]
struct SocketFixture {
    tools: Arc<Tools>,
    writer_gate: Arc<Semaphore>,
    writer_observed: mpsc::UnboundedSender<(String, bool)>,
}

async fn upgrade(
    State(fixture): State<SocketFixture>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    let id = params["client_id"].clone();
    let (writer, queue) = channel(8);
    let Ok(connection) = fixture.tools.attach_connection(&id, writer) else {
        return StatusCode::CONFLICT.into_response();
    };
    ws.on_upgrade(move |socket| serve_socket(socket, connection, fixture, id, queue))
}

async fn serve_socket(
    socket: WebSocket,
    connection: HostConnection,
    f: SocketFixture,
    id: String,
    mut queue: mpsc::Receiver<Queued>,
) {
    let (mut send, mut receive) = socket.split();
    if send
        .send(Message::Text(
            json!({"type": "connected", "client_id": id})
                .to_string()
                .into(),
        ))
        .await
        .is_err()
    {
        return;
    }
    let reason = loop {
        tokio::select! {
            incoming = receive.next() => {
                let Some(Ok(Message::Text(text))) = incoming else { break "peer closed"; };
                let value: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(value["type"], "tool_call_result");
                let _ = connection.complete(RemoteResult { call_id: value["call_id"].as_str().unwrap().into(),
                    result: value["result"].as_str().unwrap().into(), is_error: value["is_error"].as_bool().unwrap() });
            }
            queued = queue.recv() => {
                let Some((write, receipt)) = queued else { break "writer closed"; };
                f.writer_gate.acquire().await.unwrap().forget();
                let wire = json!({"type": "tool_call_request", "call_id": write.call.call_id, "name": write.call.name,
                    "arguments": write.call.arguments}).to_string();
                if let Err(err) = write.check_active() {
                    let _ = f.writer_observed.send((write.call.call_id.clone(), false));
                    let _ = receipt.send(Err(err));
                    continue;
                }
                let written = tokio::select! {
                    biased;
                    () = write.cancel.cancelled() => false,
                    written = tokio::time::timeout_at(write.deadline, send.send(Message::Text(wire.into()))) => matches!(written, Ok(Ok(()))),
                };
                let _ = f.writer_observed.send((write.call.call_id, written));
                let _ = receipt.send(if written { Ok(()) } else { Err(err(ErrorKind::Unavailable, "socket write failed")) });
                if !written { break "socket write failed"; }
            }
        }
    };
    connection.detach(reason);
}

#[tokio::test]
async fn tcp_routes_and_ws_dispatch_roundtrip_with_expired_frames_never_sent() {
    let (f, tools) = Fixture::integrated();
    let slots = Arc::new(Semaphore::new(0));
    let (observed, mut writes) = mpsc::unbounded_channel();
    let (port, server) = start_loopback(&f, tools.clone(), slots.clone(), observed).await;
    let url = format!("http://127.0.0.1:{port}");
    let http = reqwest::Client::new();
    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws?client_id=actual"))
            .await
            .unwrap();
    let first = timeout(WAIT, ws.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(first.to_text().unwrap()).unwrap()["client_id"],
        "actual"
    );
    let reg = http
        .post(format!("{url}/api/tools/register"))
        .header("X-Client-Id", "actual")
        .json(&json!({"tools":[{"name":"Echo","llm_name":"SdkEcho"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(reg.status(), 200);
    assert_eq!(
        reg.json::<Value>().await.unwrap(),
        json!({"ok":true,"registered":["actual.Echo"]})
    );

    f.settings
        .set(json!({"gateway":{"remote_tool_timeout":0.08}}));
    let pending = invoke_integrated(&tools, "actual.Echo", CancellationToken::new());
    let output = finish(pending).await.unwrap();
    assert!(!output.success && output.content.contains("timed out"));
    slots.add_permits(1);
    assert!(!timeout(WAIT, writes.recv()).await.unwrap().unwrap().1);
    assert!(timeout(Duration::from_millis(50), ws.next()).await.is_err());

    f.settings.set(json!({}));
    let cancel = CancellationToken::new();
    let request = bound_request(
        &tools,
        "actual.Echo",
        Value::Object(tool_call().arguments.clone()),
    );
    let execution = tools.execute(request, cancel.clone());
    tokio::pin!(execution);
    assert!(futures_util::poll!(&mut execution).is_pending());
    cancel.cancel();
    assert_eq!(execution.await.err().unwrap().kind, ErrorKind::Cancelled);
    slots.add_permits(1);
    assert!(!timeout(WAIT, writes.recv()).await.unwrap().unwrap().1);
    assert!(timeout(Duration::from_millis(50), ws.next()).await.is_err());

    slots.add_permits(1);
    let pending = invoke_integrated(&tools, "actual.Echo", CancellationToken::new());
    let frame = timeout(WAIT, ws.next()).await.unwrap().unwrap().unwrap();
    let actual: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(actual["type"], "tool_call_request");
    assert_eq!(actual["name"], "Echo");
    assert_eq!(actual["arguments"], json!(tool_call().arguments));
    assert_eq!(
        timeout(WAIT, writes.recv()).await.unwrap().unwrap(),
        (actual["call_id"].as_str().unwrap().into(), true)
    );
    ws.send(tungstenite::Message::Text(json!({"type":"tool_call_result", "call_id":actual["call_id"], "result":"live reply", "is_error":false}).to_string().into())).await.unwrap();
    let result = finish(pending).await.unwrap();
    assert!(result.success);
    assert_eq!(result.content, "live reply");

    let path = f.sessions.root.join("tcp.txt");
    tokio::fs::write(&path, b"read over TCP").await.unwrap();
    let read = uri("/api/workspace/read", &[("path", path.to_str().unwrap())]);
    let response = http
        .get(format!("{url}{read}"))
        .header("Range", "bytes=5-8")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 206);
    assert_eq!(response.bytes().await.unwrap(), "over");
    let response = http
        .post(format!(
            "{url}/api/session/files?session_id=sid&name=tcp.txt"
        ))
        .body("uploaded over TCP")
        .send()
        .await
        .unwrap();
    let value = response.json::<Value>().await.unwrap();
    assert_eq!(
        tokio::fs::read(value["file"]["path"].as_str().unwrap())
            .await
            .unwrap(),
        b"uploaded over TCP"
    );

    slots.add_permits(1);
    let pending = invoke_integrated(&tools, "actual.Echo", CancellationToken::new());
    timeout(WAIT, ws.next()).await.unwrap().unwrap().unwrap();
    ws.close(None).await.unwrap();
    let result = finish(pending).await.unwrap();
    assert!(!result.success && result.content.contains("aborted: peer closed"));
    assert!(tools.resolve("actual.Echo").is_err());
    tools.shutdown().await.unwrap();
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

async fn start_loopback(
    f: &Fixture,
    tools: Arc<Tools>,
    gate: Arc<Semaphore>,
    observed: mpsc::UnboundedSender<(String, bool)>,
) -> (u16, JoinHandle<()>) {
    let ws = Router::new()
        .route("/ws", get(upgrade))
        .with_state(SocketFixture {
            tools,
            writer_gate: gate,
            writer_observed: observed,
        });
    let site = f.router.clone().merge(ws);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move { axum::serve(listener, site).await.unwrap() });
    (port, server)
}

#[tokio::test]
async fn compare_python_serialization_and_observed_route_responses() {
    let base: Value = serde_json::from_slice(include_bytes!("base-wire.json")).unwrap();
    let (f, tools) = Fixture::integrated();
    let (writer, mut rx) = channel(4);
    tools.attach("org.team", writer).unwrap();
    let spec = base["sdk_request"].clone();
    for (label, client, input) in [
        ("register", Some("org.team"), spec.clone()),
        ("register_duplicate", Some("org.team"), spec.clone()),
        ("register_missing_header", None, spec.clone()),
        ("register_unattached", Some("absent"), spec),
        (
            "register_bad_tool_name",
            Some("org.team"),
            json!({"tools":[{"name":"x.y"}]}),
        ),
    ] {
        compare_response(&f.router, registration(client, input), &base[label]).await;
    }
    let definition = tools.resolve("org.team.Echo").unwrap();
    assert_eq!(json!(definition.params), base["python_params"]);
    let list = json_response(&f.router, request("GET", "/api/tools", Body::empty()), 200).await;
    assert_eq!(list, base["tool_list"]["body"]);
    let call = invoke_integrated(&tools, "org.team.Echo", CancellationToken::new());
    let (write, receipt) = queued(&mut rx).await;
    assert_eq!(
        json!({"type":"tool_call_request", "call_id":"synthetic", "name": write.call.name,
        "arguments":write.call.arguments}),
        base["python_call"]
    );
    receipt.send(Ok(())).unwrap();
    let result = &base["python_result"];
    tools
        .complete(
            "org.team",
            reply(
                &write,
                result["result"].as_str().unwrap(),
                result["is_error"].as_bool().unwrap(),
            ),
        )
        .unwrap();
    assert_eq!(finish(call).await.unwrap().content, "SDK: 你好");

    compare_response(
        &f.router,
        request(
            "POST",
            "/api/session/media?session_id=sid",
            Bytes::from_static(PNG),
        ),
        &base["media_post"],
    )
    .await;
    let media_id = base["media_post"]["body"]["media"]["id"].as_str().unwrap();
    for (label, media_id) in [("media_get", media_id), ("media_invalid_id", "..")] {
        let endpoint = uri(
            "/api/session/media",
            &[("session_id", "sid"), ("media_id", media_id)],
        );
        compare_response(
            &f.router,
            request("GET", &endpoint, Body::empty()),
            &base[label],
        )
        .await;
    }
    for (label, endpoint) in [
        ("file_missing_name", "/api/session/files?session_id=sid"),
        (
            "file_missing_session",
            "/api/session/files?session_id=unknown&name=notes.txt",
        ),
    ] {
        compare_response(&f.router, request("POST", endpoint, "notes"), &base[label]).await;
    }
    let mut file = base["file_post"].clone();
    file["body"]["file"]["path"] = json!(f.sessions.root.join("sid/files/notes.txt"));
    compare_response(
        &f.router,
        request(
            "POST",
            "/api/session/files?session_id=sid&name=notes.txt",
            "notes",
        ),
        &file,
    )
    .await;
    let path = f.sessions.root.join("sp ace.html");
    let mut file = std::fs::File::create(&path).unwrap();
    std::io::Write::write_all(&mut file, b"0123456789").unwrap();
    file.set_times(
        std::fs::FileTimes::new()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_nanos(1_700_000_000_123_456_789)),
    )
    .unwrap();
    let mut stat = base["workspace_stat"].clone();
    stat["body"]["path"] = json!(path);
    let endpoint = uri("/api/workspace/stat", &[("path", path.to_str().unwrap())]);
    compare_response(&f.router, request("GET", &endpoint, Body::empty()), &stat).await;
    let endpoint = uri("/api/workspace/read", &[("path", path.to_str().unwrap())]);
    for (label, range) in [
        ("workspace_range", "bytes=2-4"),
        ("workspace_unsatisfiable", "bytes=10-"),
        ("workspace_bad_range", "units=10-"),
        ("workspace_multi_range", "bytes=0-1,8-9"),
        ("workspace_out_of_u64", "bytes=18446744073709551616-"),
        (
            "workspace_repeated_range",
            "bytes=2-4,2-4,2-4,2-4,2-4,2-4,2-4,2-4,2-4,2-4,2-4,2-4,2-4,2-4,2-4,2-4,2-4",
        ),
    ] {
        let mut req = request("GET", &endpoint, Body::empty());
        req.headers_mut().insert("range", range.parse().unwrap());
        compare_response(&f.router, req, &base[label]).await;
    }
    println!(
        "BASE comparison passed for registration/schema, WS frames, upload/download and workspace Range"
    );
}

async fn compare_response(router: &Router, req: Request<Body>, base: &Value) {
    let res = response(router, req).await;
    assert_eq!(
        u64::from(res.status().as_u16()),
        base["status"].as_u64().unwrap()
    );
    let json_mime = base["headers"]["content-type"] == "application/json";
    let multipart = "multipart/byteranges; boundary=";
    let boundaries = base["headers"]["content-type"]
        .as_str()
        .and_then(|mime| mime.strip_prefix(multipart))
        .map(|expected| {
            let actual = res.headers()["content-type"]
                .to_str()
                .unwrap()
                .strip_prefix(multipart)
                .unwrap();
            (wire_hex(expected.as_bytes()), wire_hex(actual.as_bytes()))
        });
    for (name, value) in base["headers"].as_object().unwrap() {
        if name == "vary" || (json_mime && name == "content-length") {
            continue;
        }
        if name != "content-type" || boundaries.is_none() {
            assert_eq!(
                res.headers()[name].to_str().unwrap(),
                value.as_str().unwrap(),
                "header {name}"
            );
        }
    }
    let bytes = to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
    if json_mime {
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            base["body"]
        );
    } else {
        let expected = base["body"].as_str().unwrap();
        let expected = boundaries.map_or_else(
            || expected.into(),
            |(old, new)| expected.replace(&old, &new),
        );
        assert_eq!(wire_hex(&bytes), expected);
    }
}

fn wire_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(out, "{byte:02x}").unwrap();
    }
    out
}

#[tokio::test]
async fn deadline_is_based_on_frame_admission_and_not_caller_poll_time() {
    let f = Fixture::new();
    f.settings
        .set(json!({"gateway":{"remote_tool_timeout":0.08}}));
    let (writer, mut rx) = channel(2);
    f.host.attach("host", writer).unwrap();
    add(&f.router, "host", "Echo").await;
    let definition = f.host.resolve("host.Echo").unwrap();
    for completed_in_time in [true, false] {
        let run = f
            .host
            .execute(&definition, tool_call(), CancellationToken::new());
        tokio::pin!(run);
        assert!(futures_util::poll!(&mut run).is_pending());
        let (write, receipt) = queued(&mut rx).await;
        if completed_in_time {
            receipt.send(Ok(())).unwrap();
            f.host
                .complete("host", reply(&write, "early result", false))
                .unwrap();
            tokio::time::sleep_until(write.deadline).await;
        } else {
            tokio::time::sleep_until(write.deadline).await;
            assert!(
                f.host
                    .complete("host", reply(&write, "late result", false))
                    .is_err()
            );
            receipt.send(Ok(())).unwrap();
        }
        let output = run.await.unwrap();
        assert_eq!(output.success, completed_in_time);
        assert!(output.content.contains(if completed_in_time {
            "early result"
        } else {
            "timed out"
        }));
        assert!(write.cancel.is_cancelled());
    }
}

#[tokio::test]
async fn shutdown_settles_an_unpolled_tool_future_and_allows_parallel_shutdown() {
    let f = Fixture::new();
    let (writer, mut rx) = channel(2);
    f.host.attach("host", writer).unwrap();
    add(&f.router, "host", "Echo").await;
    let definition = f.host.resolve("host.Echo").unwrap();
    let run = f
        .host
        .execute(&definition, tool_call(), CancellationToken::new());
    tokio::pin!(run);
    assert!(futures_util::poll!(&mut run).is_pending());
    let (write, _receipt) = queued(&mut rx).await;
    timeout(WAIT, async {
        tokio::try_join!(f.host.shutdown(), f.host.shutdown()).unwrap();
    })
    .await
    .unwrap();
    assert!(write.cancel.is_cancelled());
    assert!(f.host.resolve("host.Echo").is_err());
    assert!(
        f.host
            .complete("host", reply(&write, "late", false))
            .is_err()
    );
    assert_eq!(
        run.await.unwrap().content,
        "remote tool call aborted: gateway shutting down"
    );
}

#[cfg(unix)]
#[test]
fn workspace_cancelled_body_is_tracked_until_the_blocking_read_finishes() {
    use http_body_util::BodyExt;
    use std::{
        fs::File,
        io::Write,
        os::{
            fd::{AsRawFd, OwnedFd},
            unix::net::UnixStream,
        },
    };

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let f = Fixture::new();
        let path = f.sessions.root.join("stream.txt");
        std::fs::write(&path, b"stream").unwrap();
        let read = uri("/api/workspace/read", &[("path", path.to_str().unwrap())]);
        let (started, ready) = oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let occupied = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            let _ = gate.recv();
        });
        ready.await.unwrap();
        let mut held = Vec::new();
        for _ in 0..64 {
            let opened = timeout(
                WAIT,
                response(&f.router, request("GET", &read, Body::empty())),
            )
            .await
            .unwrap();
            assert_eq!(opened.status(), 200);
            held.push(opened.into_body());
        }
        let mut complete = held.pop().unwrap();
        assert_eq!(
            timeout(WAIT, complete.frame())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .into_data()
                .unwrap(),
            b"stream".as_slice()
        );

        let (source, mut writer) = UnixStream::pair().unwrap();
        let observer = source.try_clone().unwrap();
        let mut in_flight = super::workspace::asset_body(
            File::from(OwnedFd::from(source)),
            2,
            f.host.admit().unwrap(),
        );
        writer.write_all(b"a").unwrap();
        {
            let frame = in_flight.frame();
            tokio::pin!(frame);
            assert!(futures_util::poll!(&mut frame).is_pending());
            timeout(WAIT, async {
                loop {
                    let mut pending: libc::c_int = -1;
                    assert_eq!(
                        unsafe { libc::ioctl(observer.as_raw_fd(), libc::FIONREAD, &mut pending) },
                        0
                    );
                    if pending == 0 {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        drop(in_flight);
        drop(complete);
        drop(held);
        let shutdown = f.host.shutdown();
        tokio::pin!(shutdown);
        assert!(futures_util::poll!(&mut shutdown).is_pending());
        writer.write_all(b"b").unwrap();
        timeout(WAIT, shutdown).await.unwrap().unwrap();
        let closed = response(&f.router, request("HEAD", &read, Body::empty())).await;
        assert_eq!(closed.status(), 503);
        release.send(()).unwrap();
        occupied.await.unwrap();
    });
}

#[tokio::test]
async fn integrated_workspace_reports_unreadable_paths_and_malformed_ranges() {
    let (f, _) = Fixture::integrated();
    let path = f.workspace().join("data.bin");
    std::fs::write(&path, [1, 2, 3]).unwrap();
    let uri = format!("/api/workspace/read?path={}", path.display());
    let reply = response(&f.router, request("GET", &uri, Body::empty())).await;
    assert_eq!(reply.headers()["content-type"], "application/octet-stream");
    for range in [
        "bytes=none,0-2",
        "bytes=-invalid,0-2",
        "bytes=x-2,0-2",
        "bytes=0-y,0-2",
    ] {
        let mut ranged = request("GET", &uri, Body::empty());
        ranged.headers_mut().insert("range", range.parse().unwrap());
        let reply = response(&f.router, ranged).await;
        assert_eq!(reply.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            to_bytes(reply.into_body(), 16).await.unwrap().as_ref(),
            [1, 2, 3]
        );
    }
    let mut head = request("HEAD", &uri, Body::empty());
    head.headers_mut()
        .insert("range", "bytes=5-6".parse().unwrap());
    let reply = response(&f.router, head).await;
    assert_eq!(reply.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(reply.headers()["content-range"], "bytes */3");
    assert!(to_bytes(reply.into_body(), 16).await.unwrap().is_empty());

    for (path, status, detail) in [
        (path.join("missing"), 400, "cannot read"),
        (f.workspace().to_owned(), 400, "is a directory"),
        (f.workspace().join("missing"), 404, "no such entry"),
    ] {
        let uri = format!("/api/workspace/read?path={}", path.display());
        let reply = json_response(&f.router, request("GET", &uri, Body::empty()), status).await;
        assert!(
            reply["detail"].as_str().unwrap().contains(detail),
            "{reply}"
        );
    }
}

#[tokio::test]
async fn integrated_upload_rejects_incomplete_body_and_config_changes_before_writing() {
    let (f, tools) = Fixture::integrated();
    let media = "/api/session/media?session_id=sid";
    let files = "/api/session/files?session_id=sid&name=notes.txt";
    f.configure(json!({"files":{"max_bytes":536_870_912}, "images":{"max_bytes":1024}}));
    let mut large = request("POST", files, Body::empty());
    large
        .headers_mut()
        .insert("content-length", "268435457".parse().unwrap());
    let outcome = json_response(&f.router, large, 400).await;
    assert_eq!(
        outcome["detail"],
        "request body length does not match Content-Length"
    );

    let settings = f.settings.clone();
    let body = Body::from_stream(futures_util::stream::once(async move {
        settings.set(json!({"images":{"max_bytes":8}}));
        Ok::<_, std::io::Error>(Bytes::from_static(PNG))
    }));
    let outcome = json_response(&f.router, request("POST", media, body), 400).await;
    assert!(
        outcome["detail"]
            .as_str()
            .unwrap()
            .contains("image too large")
    );
    assert!(!f.workspace().join("sid").exists());
    assert_eq!(tools.media_upload_counts().uploads, 0);

    f.configure(json!({"files":{"max_bytes":1024}}));
    let mut sized = request("POST", files, Body::empty());
    sized
        .headers_mut()
        .insert("content-length", "10485760".parse().unwrap());
    let value = json_response(&f.router, sized, 400).await;
    assert_eq!(
        value["detail"],
        "file too large: 10.0 MB exceeds the 1.0 KB per-file limit (config files.max_bytes)"
    );
    let invalid_name = "/api/session/files?session_id=sid&name=a%27%22%5C%0A%0D%09.txt";
    let value = json_response(&f.router, request("POST", invalid_name, Body::empty()), 400).await;
    assert!(
        value["detail"]
            .as_str()
            .unwrap()
            .contains(r#"'a\'"\\\n\r\t.txt'"#)
    );
}

#[tokio::test]
async fn integrated_session_routes_preserve_failure_classes_and_refuse_retargeting() {
    let (f, tools) = Fixture::integrated();
    for (session, status, code, detail) in [
        ("no-access", 403, "forbidden", "access denied"),
        ("timed-out", 504, "gateway_timeout", "lookup timed out"),
        ("busy", 503, "service_unavailable", "session unavailable"),
        ("broken", 500, "internal_error", "Internal Server Error"),
    ] {
        let uri = format!("/api/session/files?session_id={session}&name=notes");
        let reply = json_response(&f.router, request("POST", &uri, "body"), status).await;
        assert_eq!(reply, json!({"error":code,"detail":detail}));
    }
    for (session, status, code, detail) in [
        ("archive", 404, "session_archived", "session archived"),
        ("workspace-less", 404, "not_found", "session not found"),
        ("busy", 503, "service_unavailable", "session unavailable"),
        ("broken", 500, "internal_error", "Internal Server Error"),
    ] {
        let req = request(
            "POST",
            "/api/terminal/create",
            json!({"cols":80,"rows":24,"session_id":session}).to_string(),
        );
        let reply = json_response(&f.router, req, status).await;
        assert_eq!(reply, json!({"error":code,"detail":detail}));
    }
    let invalid = json_response(
        &f.router,
        request("POST", "/api/terminal/create", "[]"),
        422,
    )
    .await;
    assert_eq!(invalid["error"], "validation_error");
    assert_eq!(tools.terminals().count(), 0);

    let generation = f.sessions.generation.clone();
    let body = Body::from_stream(futures_util::stream::once(async move {
        generation.store(2, Ordering::SeqCst);
        Ok::<_, std::io::Error>(Bytes::from_static(b"private sample"))
    }));
    let uri = "/api/session/files?session_id=retarget&name=notes";
    let reply = json_response(&f.router, request("POST", uri, body), 409).await;
    assert_eq!(reply["detail"], "session changed during upload");
    assert!(!f.workspace().join("sid").exists());
    assert!(!f.workspace().join("other").exists());
}

#[tokio::test]
async fn integrated_tool_host_accepts_inflight_calls_above_the_old_caps() {
    let (f, tools) = Fixture::integrated();
    f.configure(json!({"gateway":{"remote_tool_timeout":30}}));
    let (writer, mut outbound) = channel(1);
    let mut leases = Vec::new();
    for number in 0..129 {
        leases.push(
            tools
                .attach_connection(&format!("host{number}"), writer.clone())
                .unwrap(),
        );
    }
    assert_eq!(tools.remote_tool_host_count(), 129);

    let mut pending = Vec::new();
    let cancel = CancellationToken::new();
    for index in 0..9 {
        let name = format!("host{index}");
        add(&f.router, &name, "Echo").await;
        let reference = format!("{name}.Echo");
        for _ in 0..33 {
            let task = invoke_integrated(&tools, &reference, cancel.clone());
            let (write, receipt) = queued(&mut outbound).await;
            receipt.send(Ok(())).unwrap();
            pending.push((index, task, write));
        }
    }
    assert!(pending.iter().all(|(_, task, _)| !task.is_finished()));
    for (number, (index, task, write)) in pending.into_iter().enumerate().rev() {
        let name = format!("host{index}");
        let token = format!("result {number}");
        assert_eq!(
            tools
                .complete("host128", reply(&write, "wrong host", false))
                .unwrap_err()
                .kind,
            ErrorKind::NotFound
        );
        tools.complete(&name, reply(&write, &token, false)).unwrap();
        let output = finish(task).await.unwrap();
        assert!(output.success);
        assert_eq!(output.content, token);
    }
    let job = invoke_integrated(&tools, "host8.Echo", cancel.clone());
    let (write, receipt) = queued(&mut outbound).await;
    receipt.send(Ok(())).unwrap();
    cancel.cancel();
    assert!(matches!(finish(job).await, Err(e) if e.kind == ErrorKind::Cancelled));
    assert_eq!(
        tools
            .complete("host8", reply(&write, "late", false))
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
    drop(leases);
    assert_eq!(tools.remote_tool_host_count(), 0);
    tools.shutdown().await.unwrap();
}

#[tokio::test]
async fn integrated_terminal_upgrade_requires_platform_authorization_and_connection_owner() {
    use crate::platform::{self, AccessMode, AuthPolicy, RequestPolicy};
    use axum::middleware;

    let (f, tools) = Fixture::integrated();
    assert_eq!(
        response(&f.router, request("GET", "/ws/term", Body::empty()))
            .await
            .status(),
        503
    );

    let policy = RequestPolicy::new(
        "127.0.0.1".into(),
        vec![],
        Arc::new(|| Ok(AccessMode::Operational(Arc::new(AuthPolicy::default())))),
    );
    for (router, status) in [
        (f.router.clone(), 403),
        (
            platform::app_router(
                policy,
                CancellationToken::new(),
                vec![f.router.clone().layer(middleware::from_fn(
                    |mut request: axum::extract::Request, next: middleware::Next| async move {
                        request
                            .extensions_mut()
                            .remove::<hyper::upgrade::OnUpgrade>();
                        next.run(request).await
                    },
                ))],
            ),
            426,
        ),
    ] {
        let stop = CancellationToken::new();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(platform::serve(listener, router, stop.clone()));
        let url = format!("ws://{addr}/ws/term");
        let reply = timeout(WAIT, tokio_tungstenite::connect_async(&url))
            .await
            .unwrap();
        assert!(matches!(reply, Err(tungstenite::Error::Http(reply)) if reply.status() == status));
        stop.cancel();
        timeout(WAIT, server).await.unwrap().unwrap().unwrap();
    }
    tools.shutdown().await.unwrap();
}

#[tokio::test]
async fn chunked_uploads_apply_the_size_limit_after_the_last_chunk() {
    let (f, _) = Fixture::integrated();
    for (group, uri, sample) in [
        (
            "files",
            "/api/session/files?session_id=sid&name=reload.txt",
            b"0123456789".as_slice(),
        ),
        ("images", "/api/session/media?session_id=sid", PNG),
    ] {
        for (old, new, status) in [(4, 64, 200), (64, 4, 400), (4, 4, 400)] {
            f.configure(json!({(group): {"max_bytes": old}}));
            let (seen, first_consumed) = oneshot::channel();
            let (release, eof) = oneshot::channel();
            let split = sample.len() - 1;
            let body = Body::from_stream(async_stream::stream! {
                yield Ok::<_, std::io::Error>(Bytes::from_static(&sample[..split]));
                seen.send(()).unwrap();
                eof.await.unwrap();
                yield Ok::<_, std::io::Error>(Bytes::from_static(&sample[split..]));
            });
            let router = f.router.clone();
            let result = tokio::spawn(async move {
                json_response(&router, request("POST", uri, body), status).await
            });
            timeout(WAIT, first_consumed).await.unwrap().unwrap();
            assert!(!result.is_finished());
            f.configure(json!({(group): {"max_bytes": new}}));
            release.send(()).unwrap();
            let result = timeout(WAIT, result).await.unwrap().unwrap();
            if status == 400 {
                assert!(
                    result["detail"]
                        .as_str()
                        .unwrap()
                        .contains(&format!("{} bytes exceeds the 4 bytes", sample.len()))
                );
            } else if group == "files" {
                assert_eq!(
                    std::fs::read(result["file"]["path"].as_str().unwrap()).unwrap(),
                    sample
                );
            } else {
                let read = format!("{uri}&media_id={}", result["media"]["id"].as_str().unwrap());
                let reply = response(&f.router, request("GET", &read, Body::empty())).await;
                assert_eq!(reply.status(), StatusCode::OK);
                assert_eq!(
                    to_bytes(reply.into_body(), 1024).await.unwrap().as_ref(),
                    sample
                );
            }
        }
    }
}

#[tokio::test]
async fn registration_projects_ignored_fields_and_checks_full_json_syntax() {
    let f = Fixture::new();
    let (writer, _queue) = channel(1);
    f.host.attach("depth", writer).unwrap();
    let raw = |body: String| {
        let mut req = request("POST", "/api/tools/register", body);
        req.headers_mut()
            .insert("x-client-id", "depth".parse().unwrap());
        req
    };
    let deep = format!("{}0{}", "[".repeat(512), "]".repeat(512));
    let valid = format!(
        r#"{{"extra":{deep},"tools":[{{"name":"Echo","extra":{deep},"params":[{{"name":"tokens","type":"array","items":{{"type":"string"}},"extra":{deep}}}]}}]}}"#
    );
    for broken in [
        format!(r#"{{"tools":[{{"name":"Broken"}}],"extra":{deep}null}}"#),
        r#"{"tools":[{"name":"Broken"}],"extra":"\q"}"#.to_owned(),
    ] {
        assert_eq!(
            json_response(&f.router, raw(broken), 422).await["detail"],
            "JSON decode error"
        );
        assert!(f.host.resolve("depth.Broken").is_err());
    }
    assert_eq!(
        json_response(&f.router, raw(valid), 200).await["registered"],
        json!(["depth.Echo"])
    );
    assert_eq!(
        f.host.resolve("depth.Echo").unwrap().params[0]["items"],
        json!({"type":"string"})
    );
}
