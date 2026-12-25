use std::{fs, path::PathBuf, sync::Mutex, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::super::{
    RuntimeServices,
    fleet::FleetHealth,
    operational_routes,
    tests::{ReloadTrace, TraceOwner},
};
use super::*;
use crate::boundary::{
    CancellationToken, GatewayError, Shutdown,
    config::{ConfigSnapshot, Paths},
    model::ToolDefinition,
    tools::{ToolExecutor, ToolOutput, ToolRequest},
};

const MINIMAL: &str = include_str!("../fixtures/minimal.yaml");
const WIRE: &str = include_str!("../fixtures/settings/wire.json");

struct Sandbox {
    root: tempfile::TempDir,
    path: PathBuf,
    config: Arc<ConfigService>,
}

impl Sandbox {
    fn new(initial: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let core = root.path().join("core");
        let path = core.join("config.yaml");
        fs::create_dir(&core).unwrap();
        fs::write(&path, initial).unwrap();
        let boot = super::super::boot_with(
            Paths {
                core,
                sessions: root.path().join("sessions"),
            },
            root.path().into(),
            root.path().into(),
        );
        Self {
            root,
            path,
            config: boot.service,
        }
    }

    fn backup(&self) -> PathBuf {
        self.path.with_file_name("config.yaml.bak")
    }
}

async fn request(
    router: &Router,
    method: &str,
    uri: &str,
    content_type: Option<&str>,
    body: impl Into<Body>,
) -> (u16, Value) {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(content_type) = content_type {
        request = request.header("content-type", content_type);
    }
    let response = router
        .clone()
        .oneshot(request.body(body.into()).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or_else(|err| panic!("{uri}: {err}: {bytes:?}")),
    )
}

async fn get(router: &Router, suffix: &str) -> Value {
    let (status, body) = request(
        router,
        "GET",
        &format!("/api/settings/{suffix}"),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    body
}

async fn post(router: &Router, path: &str, body: Value) -> (u16, Value) {
    request(
        router,
        "POST",
        path,
        Some("application/json"),
        body.to_string(),
    )
    .await
}

async fn set(router: &Router, base: &Value, document: &Value) -> Value {
    let (status, receipt) = post(
        router,
        "/api/settings/set",
        json!({"base":base,"document":document}),
    )
    .await;
    assert_eq!(status, 200, "{receipt}");
    receipt
}

fn parsed(path: &std::path::Path) -> Value {
    let (value, bad_key) = super::super::input::yaml(&fs::read(path).unwrap()).unwrap();
    assert!(!bad_key);
    value.json()
}

struct NoTools;

#[async_trait::async_trait]
impl ToolExecutor for NoTools {
    fn resolve(&self, _: &str) -> Result<ToolDefinition> {
        Err(GatewayError::new(
            ErrorKind::NotFound,
            "test config has no tools",
        ))
    }

    async fn execute(&self, _: ToolRequest, _: CancellationToken) -> Result<ToolOutput> {
        unreachable!("preview cannot execute tools")
    }
}

#[tokio::test]
async fn saved_wire_shape_matches_observed_base_and_only_reports_executed_steps() {
    let sandbox = Sandbox::new(MINIMAL);
    let router = super::super::routes(sandbox.config.clone(), Arc::new(NoTools));
    let observed: Value = serde_json::from_str(WIRE).unwrap();
    let mut current = get(&router, "get").await;
    let mut actual = current.clone();
    actual["config_path"] = json!("$CONFIG_PATH");
    assert_eq!(actual, observed["get"]["response"]);
    assert_eq!(get(&router, "status").await, observed["status"]["response"]);
    let fingerprint = current["fingerprint"].clone();
    let values = &mut current["values"];
    values["gateway"] = json!({"port":39999,"cors":{"origins":["https://ui.example.test"]}});
    let (status, conflict) = post(
        &router,
        "/api/settings/set",
        json!({"document":values,"base":"stale"}),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(conflict, observed["conflict"]["response"]);
    let saved = set(&router, &fingerprint, values).await;
    assert_eq!(saved["ok"], true, "{saved}");
    let expected = &observed["saved"]["response"];
    for key in [
        "ok",
        "problems",
        "changed",
        "restart_required",
        "setup_mode_exited",
    ] {
        assert_eq!(saved[key], expected[key], "{key}");
    }
    assert_eq!(expected["warnings"], json!([]));
    assert_eq!(
        saved["warnings"],
        json!(["settings_changed event failed (Unavailable)"])
    );
    assert_eq!(saved["backup_path"], json!(sandbox.backup()));
    assert_eq!(fs::read(sandbox.backup()).unwrap(), MINIMAL.as_bytes());
    assert_eq!(
        saved["reload"]["results"].as_array().unwrap()[..2],
        [
            expected["reload"]["results"][0].clone(),
            expected["reload"]["results"][2].clone()
        ]
    );
    assert_eq!(saved["reload"]["ok"], false);
    for (step, name) in saved["reload"]["results"].as_array().unwrap()[2..]
        .iter()
        .zip(["provider", "skills & rules", "log level"])
    {
        assert_eq!(step["name"], name);
        assert_eq!(step["ok"], false);
    }
    assert_eq!(sandbox.config.current().unwrap().generation(), 2);
    let before = fs::read(&sandbox.path).unwrap();
    values["providers"][0]["protocol"] = json!("grpc");
    values["agents"][0]["model"] = json!("unknown-model");
    let mut invalid = set(&router, &saved["fingerprint"], values).await;
    assert_eq!(invalid["fingerprint"], saved["fingerprint"]);
    invalid["fingerprint"] = observed["invalid"]["response"]["fingerprint"].clone();
    assert_eq!(invalid, observed["invalid"]["response"]);
    let mut values = minimal();
    values["agents"][0]["system_prompt"] = json!("REPLACE-BY-RAW-SURROGATE");
    let body = json!({"base":saved["fingerprint"],"document":values})
        .to_string()
        .replace("REPLACE-BY-RAW-SURROGATE", r"\ud800");
    let (status, mut rejected) = request(&router, "POST", "/api/settings/set", None, body).await;
    assert_eq!(status, 200, "{rejected}");
    assert_eq!(rejected["fingerprint"], saved["fingerprint"]);
    rejected["fingerprint"] = observed["invalid_text"]["response"]["fingerprint"].clone();
    assert_eq!(rejected, observed["invalid_text"]["response"]);
    assert_eq!(fs::read(&sandbox.path).unwrap(), before);
    assert_eq!(fs::read(sandbox.backup()).unwrap(), MINIMAL.as_bytes());
}

#[tokio::test]
async fn document_keeps_safe_extensions_and_never_exports_provider_credentials() {
    let initial = MINIMAL.replace("http://127.0.0.1:38441/v1", "https://probe-user:private-token@example.test/v1?api_key=query-private")
        .replace("api_key: probe-key", "api_key: probe-key\n  extra_body:\n    stop: [END]\n    access_token: private-extension\n    thinking: {type: enabled, private: private-inner}\n    top_p: 0.1")
        + "gateway: {future.note: 'on', '': []}\nfuture: {date: 2020-02-03, flags: {false: null, 7: [null]}, wire: 1e3, float: 1.0e+3}\n";
    let sandbox = Sandbox::new(&initial);
    let settings = sandbox.config.clone();
    let router = settings_routes(settings);
    let first = get(&router, "get").await;
    let view = &first["values"]["providers"][0];
    assert_eq!(view["base_url"], "https://example.test/v1");
    assert_eq!(
        view["extra_body"],
        json!({"stop":["END"], "thinking":{"type":"enabled"}, "top_p":0.1})
    );
    assert!(!first.to_string().contains("private"));
    let mut values = first["values"].clone();
    values["providers"][0]["reasoning_effort"] = json!("high");
    values["agents"][0]["system_prompt"] = json!("[unclosed \u{85}\u{2029}");
    values["agents"][0]["max_turns"] = Value::Null;
    let saved = set(&router, &first["fingerprint"], &values).await;
    assert_eq!(saved["ok"], true, "{saved}");
    assert_eq!(
        saved["changed"],
        json!([
            "providers[0].reasoning_effort",
            "agents[0].system_prompt",
            "agents[0].max_turns"
        ])
    );
    let file = parsed(&sandbox.path);
    assert_eq!(
        file["providers"][0]["base_url"],
        "https://probe-user:private-token@example.test/v1?api_key=query-private"
    );
    assert_eq!(
        file["providers"][0]["extra_body"]["thinking"]["private"],
        "private-inner"
    );
    assert_eq!(
        file["agents"][0]["system_prompt"],
        "[unclosed \u{85}\u{2029}"
    );
    let bytes = fs::read_to_string(&sandbox.path).unwrap();
    assert!(bytes.contains("2020-02-03"));
    assert!(bytes.contains("false: null"));
    assert_eq!(file["future"]["wire"], "1e3");
    assert_eq!(file["future"]["float"], 1000.0);
    assert_eq!(file["gateway"]["future.note"], "on");
    let again = set(&router, &saved["fingerprint"], &values).await;
    assert_eq!(again["changed"], json!([]));
    assert_eq!(fs::read_to_string(&sandbox.path).unwrap(), bytes);
    assert_eq!(fs::read(sandbox.backup()).unwrap(), bytes.as_bytes());
    values["providers"][0]
        .as_object_mut()
        .unwrap()
        .remove("extra_body");
    values.as_object_mut().unwrap().remove("gateway");
    let last = set(&router, &again["fingerprint"], &values).await;
    assert_eq!(last["ok"], true, "{last}");
    let file = parsed(&sandbox.path);
    assert_eq!(
        file["providers"][0]["extra_body"],
        json!({"access_token":"private-extension", "thinking":{"private":"private-inner"}})
    );
    assert_eq!(file["future.note"], "on");
    assert_eq!(file[""], json!([]));
}

#[tokio::test]
async fn collisions_and_yaml_pairs_leave_both_files_unchanged() {
    for extra in [
        "future: root\ngateway: {future: child}\n",
        "gateway: {log: shadow}\n",
        "future: !!omap [{private-key: private-value}]\n",
        "future: !!pairs [{private-key: private-value}]\n",
    ] {
        let initial = format!("{MINIMAL}{extra}");
        let sandbox = Sandbox::new(&initial);
        fs::write(sandbox.backup(), b"previous backup").unwrap();
        let router = settings_routes(sandbox.config.clone());
        let mut current = get(&router, "get").await;
        current["values"].as_object_mut().unwrap().remove("gateway");
        let receipt = set(&router, &current["fingerprint"], &current["values"]).await;
        assert_eq!(receipt["ok"], false, "{extra}: {receipt}");
        assert_eq!(receipt["problems"][0]["path"], Value::Null);
        let hint = receipt["problems"][0]["hint"].as_str().unwrap();
        assert!(
            hint.contains(if extra.contains("!!") {
                "手工改写"
            } else {
                "重名"
            }),
            "{hint}"
        );
        assert!(!receipt.to_string().contains("private"));
        assert_eq!(fs::read(&sandbox.path).unwrap(), initial.as_bytes());
        assert_eq!(fs::read(sandbox.backup()).unwrap(), b"previous backup");
    }
}

#[tokio::test]
async fn secrets_follow_provider_identity_and_preserve_typed_map_entries() {
    let initial = MINIMAL.replace("agents:", "- name: second\n  base_url: https://other.example.test\n  api_key: probe-secret-second\n  models: [{name: other}]\nagents:")
        + "fleet: {hosts: {'east.one': {user: builder, api_key: probe-fleet-secret, nested.future: [1, true]}}}\n";
    let sandbox = Sandbox::new(&initial);
    install(&sandbox, Arc::new(Recorder::default())).await;
    let router = settings_routes(sandbox.config.clone());
    let current = get(&router, "get").await;
    let mut values = current["values"].clone();
    values["providers"].as_array_mut().unwrap().remove(0);
    values["agents"] = json!([{"name":"one", "model":"other"}]);
    values["providers"].as_array_mut().unwrap().push(json!({"name":"third", "base_url":"http://127.0.0.1:2", "api_key":null, "models":[{"name":"third"}]}));
    let rejected = set(&router, &current["fingerprint"], &values).await;
    assert_eq!(rejected["problems"][0]["path"], "providers[1].api_key");
    assert_eq!(
        rejected["warnings"],
        json!([
            "无法确定 providers[1].api_key 属于哪一项（列表结构变化且无法按身份配对），已移除该密钥，请重新填写"
        ])
    );
    values["providers"].as_array_mut().unwrap().pop();
    values["fleet"]["hosts"]["east.one"]["user"] = json!("owner");
    let saved = set(&router, &current["fingerprint"], &values).await;
    assert_eq!(saved["ok"], true, "{saved}");
    assert_eq!(saved["warnings"], json!([]));
    assert!(
        saved["changed"]
            .as_array()
            .unwrap()
            .contains(&json!("fleet.hosts[\"east.one\"].user"))
    );
    let file = parsed(&sandbox.path);
    assert_eq!(file["providers"][0]["api_key"], "probe-secret-second");
    assert_eq!(
        file["fleet"]["hosts"]["east.one"]["api_key"],
        "probe-fleet-secret"
    );
    assert_eq!(
        file["fleet"]["hosts"]["east.one"]["nested.future"],
        json!([1, true])
    );
    let current = get(&router, "get").await;
    let mut values = current["values"].clone();
    values["providers"][0]["name"] = json!("renamed");
    let renamed = set(&router, &current["fingerprint"], &values).await;
    assert_eq!(renamed["ok"], true);
    assert!(
        renamed["warnings"][0]
            .as_str()
            .unwrap()
            .contains("与磁盘上的项不一致")
    );
    let mut next = get(&router, "get").await;
    next["values"]["providers"][0]
        .as_object_mut()
        .unwrap()
        .remove("name");
    let rejected = set(&router, &next["fingerprint"], &next["values"]).await;
    assert!(
        rejected["warnings"][0]
            .as_str()
            .unwrap()
            .contains("该项没有 name")
    );
}

#[derive(Default)]
struct Recorder {
    events: Mutex<Vec<Event>>,
    fail_event: bool,
}

impl EventSink for Recorder {
    fn publish(&self, audience: Audience, event: Event) -> Result<()> {
        assert!(matches!(audience, Audience::Global));
        self.events.lock().unwrap().push(event);
        if self.fail_event {
            return Err(GatewayError::new(
                ErrorKind::Unavailable,
                "event sink closed",
            ));
        }
        Ok(())
    }
}

fn runtime_services(sandbox: &Sandbox, events: Arc<dyn EventSink>) -> RuntimeServices {
    RuntimeServices {
        events,
        ssh_config: Some(sandbox.root.path().join("ssh-config")),
        local_health: Arc::new(|| FleetHealth {
            version: "test-only".into(),
            commit: None,
            uptime: 1.0,
        }),
    }
}

async fn install(sandbox: &Sandbox, events: Arc<dyn EventSink>) -> Arc<ReloadTrace> {
    let trace = Arc::new(ReloadTrace::default());
    sandbox
        .config
        .install_runtime_with(
            Arc::new(TraceOwner(trace.clone())),
            runtime_services(sandbox, events),
        )
        .await
        .unwrap();
    trace
}

fn minimal() -> Value {
    let (value, _) = super::super::input::yaml(MINIMAL.as_bytes()).unwrap();
    value.json()
}

#[tokio::test]
async fn setup_only_exits_after_a_real_published_snapshot() {
    for initial in [
        "null\n",
        "providers: [\n",
        "- nonmapping\n",
        &format!("1: oops\n{MINIMAL}"),
    ] {
        let sandbox = Sandbox::new(initial);
        let activation = Arc::new(Recorder {
            fail_event: true,
            ..Default::default()
        });
        let trace = install(&sandbox, activation.clone()).await;
        let settings = sandbox.config.clone();
        let router = operational_routes(settings.clone(), Arc::new(NoTools))
            .merge(settings_routes(settings.clone()));
        let status = get(&router, "status").await;
        assert_eq!(status["setup_mode"], true);
        assert_eq!(status["valid"], false);
        assert_eq!(
            request(&router, "GET", "/api/models", None, Body::empty())
                .await
                .0,
            503
        );
        let receipt = set(&router, &status["fingerprint"], &minimal()).await;
        assert_eq!(receipt["setup_mode_exited"], true, "{initial}: {receipt}");
        assert!(
            receipt["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w.as_str().unwrap().contains("event failed"))
        );
        let status = get(&router, "status").await;
        assert_eq!(status["setup_mode"], false);
        assert_eq!(status["valid"], false);
        assert_eq!(
            status["problems"][0]["message"],
            "settings_changed event failed (Unavailable)"
        );
        assert_eq!(
            request(&router, "GET", "/api/models", None, Body::empty())
                .await
                .0,
            200
        );
        assert_eq!(fs::read(sandbox.backup()).unwrap(), initial.as_bytes());
        assert_eq!(
            trace.take_events(),
            ["log level", "runtime", "background jobs", "fleet"]
        );
        {
            let events = activation.events.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].fields["fingerprint"], receipt["fingerprint"]);
            assert_eq!(events[0].fields["setup_mode_exited"], false);
        }
        settings.shutdown().await.unwrap();
    }
    let sandbox = Sandbox::new("null\n");
    let router = settings_routes(sandbox.config.clone());
    let receipt = set(&router, &Value::Null, &minimal()).await;
    assert_eq!(receipt["ok"], true);
    assert_eq!(receipt["setup_mode_exited"], false);
    assert_eq!(receipt["reload"]["results"][1]["name"], "log level");
    assert_eq!(receipt["reload"]["results"][1]["ok"], false);
    assert_eq!(get(&router, "status").await["valid"], false);
}

#[tokio::test]
async fn absent_config_and_real_io_failure_leave_consistent_generation() {
    let sandbox = Sandbox::new(MINIMAL);
    let service = sandbox.config.clone();
    let router = settings_routes(service);
    fs::remove_file(&sandbox.path).unwrap();
    let before = get(&router, "get").await;
    assert_eq!(before["fingerprint"], "absent");
    assert_eq!(before["problems"].as_array().unwrap().len(), 4);
    let adopted = set(&router, &before["fingerprint"], &minimal()).await;
    assert_eq!(adopted["backup_path"], Value::Null);
    assert!(!sandbox.backup().exists());
    assert_eq!(sandbox.config.current().unwrap().generation(), 2);
    let bytes = fs::read(&sandbox.path).unwrap();
    fs::create_dir(sandbox.backup()).unwrap();
    let mut document = minimal();
    document["yolo"] = json!(true);
    let (status, error) = post(
        &router,
        "/api/settings/set",
        json!({"base":adopted["fingerprint"],"document":document}),
    )
    .await;
    assert_eq!(status, 500);
    assert!(
        error["detail"]
            .as_str()
            .unwrap()
            .contains("failed to write config.yaml")
    );
    assert_eq!(fs::read(&sandbox.path).unwrap(), bytes);
    assert_eq!(sandbox.config.current().unwrap().generation(), 2);
    fs::remove_dir(sandbox.backup()).unwrap();
    let retry = set(&router, &adopted["fingerprint"], &document).await;
    assert_eq!(retry["ok"], true);
    assert_eq!(fs::read(sandbox.backup()).unwrap(), bytes);
    assert_eq!(
        fs::read_dir(sandbox.path.parent().unwrap())
            .unwrap()
            .count(),
        2
    );
    assert!(sandbox.root.path().is_dir());
    fs::remove_file(&sandbox.path).unwrap();
    fs::create_dir(&sandbox.path).unwrap();
    let (status, read_error) =
        post(&router, "/api/settings/set", json!({"document": document})).await;
    assert_eq!(status, 500);
    assert!(
        read_error["detail"]
            .as_str()
            .unwrap()
            .contains("read current configuration bytes")
    );
}

#[tokio::test]
async fn a_disconnected_writer_finishes_and_shutdown_drains_before_returning() {
    let sandbox = Sandbox::new(MINIMAL);
    let events = Arc::new(Recorder::default());
    let trace = install(&sandbox, events.clone()).await;
    let service = sandbox.config.clone();
    let router = settings_routes(service.clone());
    let mut current = get(&router, "get").await;
    let stale = current["fingerprint"].clone();
    current["values"]["yolo"] = json!(true);
    let (entered, release) = trace.pause_at("provider");
    let client = tokio::spawn({
        let router = router.clone();
        async move { set(&router, &current["fingerprint"], &current["values"]).await }
    });
    tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .unwrap()
        .unwrap();
    client.abort();
    assert!(client.await.unwrap_err().is_cancelled());
    assert_eq!(parsed(&sandbox.path)["yolo"], true);
    assert_eq!(sandbox.config.current().unwrap().generation(), 1);
    assert!(events.events.lock().unwrap().is_empty());
    let mut peers = Vec::new();
    for _ in 0..12 {
        let mut peer = Box::pin(post(
            &router,
            "/api/settings/set",
            json!({"base":stale,"document":minimal()}),
        ));
        assert!(futures_util::poll!(&mut peer).is_pending());
        peers.push(peer);
    }
    release.send(()).unwrap();
    for response in futures_util::future::join_all(peers).await {
        assert_eq!(response.0, 409);
    }
    assert_eq!(get(&router, "status").await["setup_mode"], false);
    service.shutdown().await.unwrap();
    assert!(sandbox.config.current().is_err());
    assert_eq!(events.events.lock().unwrap().len(), 1);
    let (status, closed) =
        request(&router, "GET", "/api/settings/status", None, Body::empty()).await;
    assert_eq!(status, 503);
    assert_eq!(closed["detail"], "configuration service is stopping");
}

#[tokio::test]
async fn tcp_disconnect_during_activation_preserves_commit_and_single_notification() {
    use tokio::{
        io::AsyncWriteExt,
        net::{TcpListener, TcpStream},
    };

    let sandbox = Sandbox::new(MINIMAL);
    let recorder = Arc::new(Recorder::default());
    let trace = install(&sandbox, recorder.clone()).await;
    let config = sandbox.config.clone();
    let router = settings_routes(config.clone());
    let current = get(&router, "get").await;
    let mut document = current["values"].clone();
    document["yolo"] = json!(true);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let server = tokio::spawn(crate::platform::serve(listener, router, stop.clone()));
    let body = json!({"base":current["fingerprint"], "document":document}).to_string();
    let (entered, release) = trace.pause_at("provider");
    let mut socket = TcpStream::connect(addr).await.unwrap();
    socket.write_all(format!("POST /api/settings/set HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parsed(&sandbox.path)["yolo"], true);
    assert_eq!(fs::read(sandbox.backup()).unwrap(), MINIMAL.as_bytes());
    assert!(recorder.events.lock().unwrap().is_empty());
    drop(socket);
    release.send(()).unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let response = client
        .post(format!("http://{addr}/api/settings/set"))
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    stop.cancel();
    server.await.unwrap().unwrap();
    config.shutdown().await.unwrap();
    assert_eq!(recorder.events.lock().unwrap().len(), 1);
    assert_eq!(
        recorder.events.lock().unwrap()[0].fields["fingerprint"],
        super::super::input::fingerprint(&fs::read(&sandbox.path).unwrap())
    );
}

#[tokio::test]
async fn large_bodies_and_preview_decoding_keep_existing_route_shapes() {
    let sandbox = Sandbox::new(MINIMAL);
    let router = super::super::routes(sandbox.config.clone(), Arc::new(NoTools));
    for (body, ct) in [
        ("{}", Some("text/plain")),
        ("[]", None),
        ("{}", None),
        ("{", None),
    ] {
        let (status, response) = request(&router, "POST", "/api/settings/set", ct, body).await;
        assert_eq!(status, 422);
        assert_eq!(response["error"], "validation_error");
    }
    let (status, _) = request(
        &router,
        "POST",
        "/api/settings/set",
        None,
        " ".repeat(1024 * 1024 + 1),
    )
    .await;
    assert_eq!(status, 422);
    let path = "/api/agent/resolve";
    let (status, preview) = request(
        &router,
        "POST",
        path,
        None,
        r#"{"thinking":"off","agent":{"yolo":"1","max_turns":"3.0"},"ignored":"\ud800"}"#,
    )
    .await;
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["yolo"], true);
    assert_eq!(preview["thinking"], false);
    for (body, field) in [
        (r#"{"template":"\ud800"}"#, "template"),
        (r#"{"workspace":"\ud800"}"#, "workspace"),
        (
            r#"{"agent":{"append_system_prompt":"\ud800"}}"#,
            "append_system_prompt",
        ),
        (r#"{"agent":{"tools":["\ud800"]}}"#, "tools[0]"),
    ] {
        let (status, response) = request(
            &router,
            "POST",
            path,
            Some("application/vnd.wing+json; charset=utf-8"),
            body,
        )
        .await;
        assert_eq!(status, 400, "{response}");
        assert!(response["detail"].as_str().unwrap().contains(field));
    }
    let (status, _) = post(
        &router,
        path,
        json!({"thinking":"unsure","agent":{"max_turns":"not-a-number"}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY.as_u16());
    assert_eq!(
        post(&router, path, json!({"agent":{"max_turns":1.5}}))
            .await
            .0,
        422
    );
}

#[tokio::test]
async fn duplicate_providers_and_ambiguous_auth_items_do_not_silently_share_keys() {
    let initial = format!("{}gateway: {{auth: {{keys: [{{key: abcdef-1234}}, {{key: foobar-2345}}]}}}}\n", MINIMAL.replace("agents:", "- name: probe\n  base_url: https://other.example.test\n  api_key: second-secret\n  models: [{name: other}]\n- 5\nagents:"));
    let sandbox = Sandbox::new(&initial);
    let router = settings_routes(sandbox.config);
    let before = get(&router, "get").await;
    assert_eq!(before["values"]["providers"][2], 5);
    let receipt = set(&router, &before["fingerprint"], &before["values"]).await;
    assert_eq!(receipt["ok"], false);
    let warnings = receipt["warnings"].as_array().unwrap();
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .contains("providers[0].api_key")
    );
    assert!(warnings[0].as_str().unwrap().contains("已移除"));
    assert!(warnings[2].as_str().unwrap().contains("该列表没有身份字段"));
    assert_eq!(fs::read(&sandbox.path).unwrap(), initial.as_bytes());
}

#[tokio::test]
async fn supported_yaml_tags_remain_typed_and_legacy_hook_values_stay_opaque() {
    let long = "alphabet".repeat(140);
    let initial = format!(
        "{MINIMAL}future:\n  binary: !!binary AA==\n  stamp: !!timestamp 2026-01-01\n  set: !!set {{key: null}}\n  typed: !!str 456\n  big: 18446744073709551616\n  small: -9223372036854775809\n  octal: -077\n  obsolete: 0o77\n  word: ON\n  negative_infinity: -.inf\n  positive_infinity: .inf\n  ? '{long}'\n  : {{null: name}}\nhooks: ['missing-dir/*.py']\n"
    );
    let sandbox = Sandbox::new(&initial);
    install(&sandbox, Arc::new(Recorder::default())).await;
    let router = settings_routes(sandbox.config);
    let current = get(&router, "get").await;
    assert!(current["values"].get("hooks").is_none());
    assert_eq!(current["problems"], json!([]));
    let mut update = current["values"].clone();
    update["providers"][0]["extra_body"] =
        json!({"temperature":1.0e-100,"custom_large_float":1.0e100});
    let receipt = set(&router, &current["fingerprint"], &update).await;
    assert_eq!(receipt["ok"], true, "{receipt}");
    assert_eq!(receipt["warnings"], json!([]));
    assert!(!receipt["reload"].to_string().contains("hooks"));
    let written = fs::read_to_string(&sandbox.path).unwrap();
    for text in [
        "!!binary",
        "!!timestamp",
        "!!set",
        "18446744073709551616",
        "-9223372036854775809",
        "-63",
        "\"0o77\"",
        "word: true",
        "-.inf",
        ".inf",
        "1.0e-100",
        "1.0e+100",
    ] {
        assert!(written.contains(text), "missing {text}: {written}");
    }
    assert!(written.contains(&format!("? {long}")));
    assert!(!get(&router, "schema").await.to_string().contains("hooks"));
}

#[test]
fn failing_main_rename_restores_backups_with_or_without_previous_bytes() {
    use std::io::Write;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.yaml");
    let bak = directory.path().join("config.yaml.bak");
    fs::create_dir(&path).unwrap();
    let stage = |bytes: &[u8]| {
        let mut file = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
        file.write_all(bytes).unwrap();
        file
    };
    for old in [None, Some(b"previous backup".as_slice())] {
        if let Some(bytes) = old {
            fs::write(&bak, bytes).unwrap();
        }
        let error = save::replace_with_backup(
            stage(b"new config"),
            &path,
            stage(b"old config"),
            &bak,
            old.map(stage),
            || Ok(()),
        )
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Internal);
        assert!(path.is_dir());
        assert_eq!(fs::read(&bak).ok().as_deref(), old);
    }
}

#[tokio::test]
async fn settings_owner_handles_manual_reload_and_reports_config_and_command_failures() {
    let sandbox = Sandbox::new(MINIMAL);
    install(&sandbox, Arc::new(Recorder::default())).await;
    let settings = sandbox.config.clone();
    let router = settings_routes(settings.clone());
    let mut before = get(&router, "get").await;
    before["values"]["commands"] = json!({"paths":["~wing-s7-nonexistent-7c491791/*.md"]});
    let receipt = set(&router, &before["fingerprint"], &before["values"]).await;
    assert_eq!(receipt["ok"], true);
    assert_eq!(receipt["reload"]["ok"], false);
    assert_eq!(receipt["reload"]["results"][1]["name"], "prompt commands");
    assert_eq!(receipt["reload"]["results"][1]["ok"], false);
    assert_eq!(sandbox.config.current().unwrap().generation(), 2);
    fs::remove_file(&sandbox.path).unwrap();
    let failed = settings.reload().await.unwrap();
    assert!(
        failed.results[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("created template")
    );
    let failed = settings.reload().await.unwrap();
    assert!(!failed.ok);
    assert!(
        failed.results[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("Invalid config")
    );
    fs::write(&sandbox.path, MINIMAL).unwrap();
    assert!(settings.reload().await.unwrap().ok);
    assert_eq!(sandbox.config.current().unwrap().generation(), 3);
    settings.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_staged_runtime_keeps_setup_and_reports_the_latest_named_problem() {
    let sandbox = Sandbox::new(MINIMAL);
    let trace = Arc::new(ReloadTrace::default());
    trace.configure_failures(&["runtime"]);
    let events = Arc::new(Recorder::default());
    let service = sandbox.config.clone();
    let startup = service
        .install_runtime_with(
            Arc::new(TraceOwner(trace.clone())),
            runtime_services(&sandbox, events.clone()),
        )
        .await
        .unwrap();
    assert!(!startup.setup_mode_exited);
    let router = super::super::routes(service.clone(), Arc::new(NoTools));
    let status = get(&router, "status").await;
    assert_eq!(status["valid"], false);
    assert_eq!(status["setup_mode"], true);
    assert_eq!(status["problems"][0]["path"], Value::Null);
    assert!(
        status["problems"][0]["message"]
            .as_str()
            .unwrap()
            .contains("runtime:")
    );
    assert_eq!(post(&router, "/api/system/reload", json!({})).await.0, 503);
    fs::write(&sandbox.path, "gateway: [").unwrap();
    let next = service.activate().await.unwrap();
    assert_eq!(next.reload.results[0].name, "config.yaml");
    assert!(!next.reload.ok);
    let (status, body) = request(&router, "GET", "/api/models", None, Body::empty()).await;
    assert_eq!(status, 503);
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("config.yaml: Could not read config")
    );
    assert!(
        !body["detail"]
            .as_str()
            .unwrap()
            .contains("isolated runtime failure")
    );
    let status = get(&router, "status").await;
    assert!(
        status["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|problem| {
                problem["message"]
                    .as_str()
                    .unwrap()
                    .contains("config.yaml: Could not read config")
            })
    );
    let mut invalid = minimal();
    invalid["commands"] = json!({"paths":["~wing-s7-nonexistent-7c491791/*.md"]});
    let receipt = set(&router, &status["fingerprint"], &invalid).await;
    assert_eq!(receipt["ok"], true);
    assert_eq!(receipt["reload"]["ok"], false);
    assert_eq!(receipt["setup_mode_exited"], false);
    let status = get(&router, "status").await;
    assert_eq!(status["valid"], false);
    assert!(
        status["problems"][0]["message"]
            .as_str()
            .unwrap()
            .contains("prompt commands:")
    );
    assert!(service.current().is_err());
    assert!(service.active_runtime().unwrap().is_none());
    trace.configure_failures(&[]);
    let receipt = set(&router, &status["fingerprint"], &minimal()).await;
    assert_eq!(receipt["setup_mode_exited"], true);
    assert_eq!(receipt["reload"]["ok"], true);
    assert_eq!(service.current().unwrap().generation(), 2);
    {
        let events = events.events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_ne!(
            events[0].fields["fingerprint"],
            events[1].fields["fingerprint"]
        );
    }
    service.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_sexagesimal_and_typed_freeform_values_survive_unrelated_edit() {
    let original = MINIMAL.replace("api_key: probe-key", "api_key: probe-key\n  extra_body: {custom: {7: seven}, thinking: {type: enabled, private: sensitive}, stop: END}")
        + "future: {duration: 1:20, text: '1:20', fractional: -1:20.5, default_underscores: 2_048, ratio: 1_000.125, signed_text: +.25, huge: 12345678901234567890123456789012345678901234567890}\n";
    let sandbox = Sandbox::new(&original);
    let router = settings_routes(sandbox.config.clone());
    let mut current = get(&router, "get").await;
    assert_eq!(current["problems"], json!([]));
    assert_eq!(
        current["values"]["providers"][0]["extra_body"],
        json!({"thinking":{"type":"enabled"},"stop":"END"})
    );
    assert_eq!(
        current["secrets"]["providers[0].extra_body"]["state"],
        "set"
    );
    assert!(!current.to_string().contains("sensitive"));
    current["values"]["yolo"] = json!(true);
    let receipt = set(&router, &current["fingerprint"], &current["values"]).await;
    assert_eq!(receipt["changed"], json!(["yolo"]));
    assert_eq!(receipt["ok"], true, "{receipt}");
    let current = get(&router, "get").await;
    let output = fs::read_to_string(&sandbox.path).unwrap();
    assert!(output.contains("duration: 80"), "{output}");
    assert!(output.contains("text: \"1:20\""), "{output}");
    assert!(output.contains("fractional: -80.5"), "{output}");
    assert!(output.contains("default_underscores: 2048"), "{output}");
    assert!(output.contains("ratio: 1000.125"), "{output}");
    assert!(output.contains("signed_text: \"+.25\""), "{output}");
    assert!(
        output.contains("huge: 12345678901234567890123456789012345678901234567890"),
        "{output}"
    );
    assert!(output.contains("7: seven"), "{output}");
    let snapshot = sandbox.config.current().unwrap();
    assert_eq!(
        snapshot.provider("probe").unwrap().options["extra_body"]["custom"],
        json!({"7":"seven"})
    );
    let mut edit = current["values"].clone();
    edit["providers"][0]["extra_body"]["thinking"] = json!(false);
    let receipt = set(&router, &current["fingerprint"], &edit).await;
    assert_eq!(receipt["ok"], false, "{receipt}");
    assert_eq!(
        receipt["problems"][0]["path"],
        "providers[0].extra_body.thinking"
    );
    assert_eq!(receipt["problems"][0]["kind"], "conflict");
    assert!(!receipt.to_string().contains("sensitive"));
    assert_eq!(fs::read_to_string(&sandbox.path).unwrap(), output);
    assert_eq!(fs::read(sandbox.backup()).unwrap(), original.as_bytes());
}

#[test]
fn editor_committing_after_backup_is_detected_and_previous_backup_restored() {
    use std::io::Write;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.yaml");
    let backup = directory.path().join("config.yaml.bak");
    fs::write(&path, b"base").unwrap();
    fs::write(&backup, b"old backup").unwrap();
    let stage = |bytes: &[u8]| {
        let mut file = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
        file.write_all(bytes).unwrap();
        file
    };
    let base = super::super::input::config_fingerprint(&path).unwrap();
    save::verify_disk(&path, &base).unwrap();
    let failure = save::replace_with_backup(
        stage(b"incoming"),
        &path,
        stage(b"base"),
        &backup,
        Some(stage(b"old backup")),
        || {
            assert_eq!(fs::read(&backup).unwrap(), b"base");
            stage(b"external editor").persist(&path).unwrap();
            save::verify_disk(&path, &base)
        },
    )
    .unwrap_err();
    assert_eq!(failure.kind, ErrorKind::Conflict);
    assert_eq!(fs::read(&path).unwrap(), b"external editor");
    assert_eq!(fs::read(&backup).unwrap(), b"old backup");
}

#[tokio::test]
async fn detached_save_retains_failure_and_manual_reload_clears_only_activation_failure() {
    let sandbox = Sandbox::new(MINIMAL);
    let events = Arc::new(Recorder {
        fail_event: true,
        ..Default::default()
    });
    let trace = install(&sandbox, events.clone()).await;
    trace.configure_failures(&["provider"]);
    let (entered, release) = trace.pause_at("provider");
    let settings = sandbox.config.clone();
    let router = settings_routes(settings.clone());
    let mut current = get(&router, "get").await;
    current["values"]["yolo"] = json!(true);
    let request = tokio::spawn({
        let router = router.clone();
        async move { set(&router, &current["fingerprint"], &current["values"]).await }
    });
    tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .unwrap()
        .unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while settings.last_failure().unwrap().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let status = get(&router, "status").await;
    assert_eq!(status["valid"], false);
    assert_eq!(status["setup_mode"], false);
    assert!(
        status["problems"][0]["message"]
            .as_str()
            .unwrap()
            .contains("provider: isolated provider failure")
    );
    assert!(!status.to_string().contains("event sink closed"));
    assert_eq!(parsed(&sandbox.path)["yolo"], true);
    assert_eq!(sandbox.config.current().unwrap().generation(), 2);
    trace.configure_failures(&[]);
    assert!(settings.reload().await.unwrap().ok);
    let after = get(&router, "status").await;
    assert_eq!(after["valid"], false);
    assert_eq!(after["problems"].as_array().unwrap().len(), 1);
    assert_eq!(
        after["problems"][0]["message"],
        "settings_changed event failed (Unavailable)"
    );
    settings.shutdown().await.unwrap();
    let retained = settings.last_failure().unwrap().unwrap();
    assert_eq!(retained.notification, Some(ErrorKind::Unavailable));
    assert!(retained.activation.is_empty());
    assert_eq!(retained.fingerprint, status["fingerprint"]);
}

#[tokio::test]
async fn fleet_is_reconciled_through_setup_save_reload_and_shutdown() {
    let sandbox = Sandbox::new("null\n");
    let sink = Arc::new(Recorder::default());
    let services = runtime_services(&sandbox, sink.clone());
    let ssh = services.ssh_config.clone().unwrap();
    let access = sandbox.config.clone();
    let trace = Arc::new(ReloadTrace::default());
    let startup = access
        .install_runtime_with(Arc::new(TraceOwner(trace)), services)
        .await
        .unwrap();
    assert!(!startup.setup_mode_exited);
    assert!(access.active_runtime().unwrap().is_none());

    fs::create_dir(&ssh).unwrap();
    let settings = settings_routes(access.clone());
    let mut values = minimal();
    values["fleet"] = json!({"enabled":true,"include":["first"],"connect_timeout_seconds":0.2});
    let repaired = set(&settings, &Value::Null, &values).await;
    assert_eq!(repaired["ok"], true);
    assert_eq!(repaired["setup_mode_exited"], true);
    assert_eq!(repaired["reload"]["ok"], false);
    assert!(
        repaired["reload"]["results"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("Fleet reconciliation failed")
    );
    let active = access.active_runtime().unwrap().unwrap();
    let host_names = |hosts: Value| {
        hosts["hosts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|host| host["alias"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    fs::remove_dir(&ssh).unwrap();
    fs::write(&ssh, "Host first second\n HostName 127.0.0.1\n Port 1\n").unwrap();
    let (status, hosts) = post(&active.router, "/api/fleet/refresh", json!({})).await;
    assert_eq!(status, 200);
    assert_eq!(host_names(hosts), ["local", "first"]);

    values["fleet"]["include"] = json!(["second"]);
    let saved = set(&settings, &repaired["fingerprint"], &values).await;
    assert_eq!(saved["reload"]["ok"], true);
    assert_eq!(saved["setup_mode_exited"], false);
    let (_, hosts) = request(
        &active.router,
        "GET",
        "/api/fleet/hosts",
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(host_names(hosts), ["local", "second"]);

    fs::write(
        &sandbox.path,
        MINIMAL.to_owned() + "fleet: {enabled: false}\n",
    )
    .unwrap();
    assert!(access.reload().await.unwrap().ok);
    let (_, hosts) = request(
        &active.router,
        "GET",
        "/api/fleet/hosts",
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(host_names(hosts), ["local"]);
    {
        let events = sink.events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].fields["fingerprint"], repaired["fingerprint"]);
        assert_eq!(events[1].fields["fingerprint"], saved["fingerprint"]);
    }
    access.shutdown().await.unwrap();
    assert_eq!(
        post(&active.router, "/api/fleet/refresh", json!({}))
            .await
            .0,
        503
    );
}

#[tokio::test]
async fn settings_and_preview_reject_positional_json_and_preview_matches_base_integer_grammar() {
    let sandbox = Sandbox::new(MINIMAL);
    let router = super::super::routes(sandbox.config, Arc::new(NoTools));
    let (status, _) = post(&router, "/api/settings/set", json!([null, minimal()])).await;
    assert_eq!(status, 422);
    assert_eq!(fs::read(&sandbox.path).unwrap(), MINIMAL.as_bytes());
    assert!(!sandbox.path.with_file_name("config.yaml.bak").exists());
    let path = "/api/agent/resolve";
    for invalid in [
        json!([]),
        json!([null, null, null, null]),
        json!({"agent":[null,null,null,null,null,null,null]}),
        json!({"agent":{"max_turns":"3e0"}}),
        json!({"agent":{"max_turns":"3.0_0"}}),
        json!({"agent":{"max_turns":"3."}}),
    ] {
        assert_eq!(post(&router, path, invalid).await.0, 422);
    }
    for accepted in [
        "1_000",
        "003.0",
        " +3.000 ",
        "99999999999999999999999999999999999.0",
    ] {
        let (status, response) = post(&router, path, json!({"agent":{"max_turns":accepted}})).await;
        assert_eq!(status, 200, "{accepted}: {response}");
    }
    let (status, response) = request(
        &router,
        "POST",
        path,
        None,
        r#"{"agent":{"append_syst\u0065m_prompt":"\ud800"}}"#,
    )
    .await;
    let reference: Value = serde_json::from_str(WIRE).unwrap();
    assert_eq!(status, 400);
    assert_eq!(response, reference["preview_surrogate"]["response"]);
}

#[tokio::test]
async fn settings_http_keeps_the_live_revision_when_an_editor_replaces_the_commit() {
    let sandbox = Sandbox::new(MINIMAL);
    let events = Arc::new(Recorder::default());
    let trace = install(&sandbox, events.clone()).await;
    let live = sandbox.config.active_runtime().unwrap().unwrap();
    let router = super::super::routes(sandbox.config.clone(), Arc::new(NoTools));
    let view = get(&router, "get").await;
    let mut document = view["values"].clone();
    document["agents"][0]["system_prompt"] = json!("committed A");
    document["gateway"]["auth"] = json!({"enabled":true,"keys":[]});
    let (entered, release) = trace.pause_at("provider");
    let request = tokio::spawn({
        let router = router.clone();
        async move { set(&router, &view["fingerprint"], &document).await }
    });
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .unwrap()
        .unwrap();
    let committed = fs::read(&sandbox.path).unwrap();
    assert_eq!(
        parsed(&sandbox.path)["agents"][0]["system_prompt"],
        "committed A"
    );
    assert_eq!(fs::read(sandbox.backup()).unwrap(), MINIMAL.as_bytes());
    let external = MINIMAL.replace("- name: one", "- name: external");
    let editor = sandbox.path.with_extension("editor");
    fs::write(&editor, &external).unwrap();
    fs::rename(&editor, &sandbox.path).unwrap();
    release.send(()).unwrap();
    let receipt = request.await.unwrap();
    assert_eq!(receipt["ok"], true);
    assert_eq!(
        receipt["fingerprint"],
        super::super::input::fingerprint(&committed)
    );
    assert_eq!(receipt["reload"]["ok"], false);
    assert_eq!(
        receipt["reload"]["results"],
        json!([{"name":"config.yaml","ok":false,"detail":"config.yaml changed after the settings write"}])
    );
    assert_eq!(fs::read_to_string(&sandbox.path).unwrap(), external);
    assert_eq!(fs::read(sandbox.backup()).unwrap(), MINIMAL.as_bytes());
    let current = sandbox.config.active_runtime().unwrap().unwrap();
    assert!(Arc::ptr_eq(&current.snapshot, &live.snapshot));
    assert!(Arc::ptr_eq(&current.auth, &live.auth));
    assert_eq!(events.events.lock().unwrap().len(), 1);
    assert_eq!(
        events.events.lock().unwrap()[0].fields["fingerprint"],
        receipt["fingerprint"]
    );
    let status = get(&router, "status").await;
    assert_eq!(status["valid"], false);
    assert_eq!(
        status["fingerprint"],
        super::super::input::fingerprint(external.as_bytes())
    );
    assert!(
        status["problems"]
            .to_string()
            .contains("changed after the settings write")
    );
    let (code, reload) = post(&router, "/api/system/reload", json!({})).await;
    assert_eq!(code, 200);
    assert_eq!(reload["ok"], true);
    let (code, resolved) = post(&router, "/api/agent/resolve", json!({})).await;
    assert_eq!(code, 200);
    assert_eq!(resolved["template_name"], "external");
    assert_eq!(get(&router, "status").await["valid"], true);
    sandbox.config.drain_runtime().await.unwrap();
}

#[tokio::test]
async fn settings_preserve_large_legacy_values_and_stream_a_large_previous_backup() {
    let value = "x".repeat(1024 * 1024 + 1);
    let initial = format!("{MINIMAL}legacy: '{value}'\n");
    let sandbox = Sandbox::new(&initial);
    let prior_backup = fs::File::create(sandbox.backup()).unwrap();
    prior_backup.set_len(8 * 1024 * 1024 + 1).unwrap();
    let router = settings_routes(sandbox.config.clone());
    let view = get(&router, "get").await;
    assert_eq!(view["setup_mode"], false);
    assert_eq!(view["values"].get("legacy"), None);
    let mut document = view["values"].clone();
    document["agents"][0]["system_prompt"] = json!("preserve the legacy value");
    let receipt = set(&router, &view["fingerprint"], &document).await;
    assert_eq!(receipt["ok"], true, "{receipt}");
    assert_eq!(
        parsed(&sandbox.path)["legacy"].as_str(),
        Some(value.as_str())
    );
    assert_eq!(fs::read(sandbox.backup()).unwrap(), initial.as_bytes());
}

#[tokio::test]
async fn settings_repair_an_unparsable_large_main_and_preserve_its_exact_bytes() {
    use super::super::input::fingerprint;

    let initial = format!("providers: [\n#{}", "z".repeat(8 * 1024 * 1024));
    let sandbox = Sandbox::new(&initial);
    install(&sandbox, Arc::new(Recorder::default())).await;
    let router = settings_routes(sandbox.config.clone());
    let view = get(&router, "get").await;
    assert_eq!(view["setup_mode"], true);
    assert_eq!(view["fingerprint"], fingerprint(initial.as_bytes()));
    assert!(view["problems"].to_string().contains("不是合法 YAML"));
    let (code, _) = post(
        &router,
        "/api/settings/set",
        json!({"base":"absent","document":minimal()}),
    )
    .await;
    assert_eq!(code, 409);
    assert!(!sandbox.backup().exists());
    let receipt = set(&router, &view["fingerprint"], &minimal()).await;
    assert_eq!(receipt["setup_mode_exited"], true, "{receipt}");
    assert_eq!(receipt["reload"]["ok"], true);
    assert_eq!(fs::read(sandbox.backup()).unwrap(), initial.as_bytes());
    assert_eq!(get(&router, "status").await["valid"], true);
    sandbox.config.drain_runtime().await.unwrap();
}

#[tokio::test]
async fn settings_delete_visible_options_and_keep_masks_until_the_url_is_edited() {
    let original = MINIMAL.replace("/v1\n", "/v1?access_token=query-private#fragment-private\n").replace(
        "api_key: probe-key",
        "api_key: probe-key\n  extra_body: {seed: 7, stop: [END], access_token: extension-private}",
    );
    let sandbox = Sandbox::new(&original);
    let events = Arc::new(Recorder::default());
    install(&sandbox, events.clone()).await;
    let router = settings_routes(sandbox.config.clone());
    let first = get(&router, "get").await;
    assert_eq!(
        first["values"]["providers"][0]["extra_body"],
        json!({"seed":7,"stop":["END"]})
    );
    assert!(!first.to_string().contains("private"));
    let mut document = first["values"].clone();
    document["providers"][0]["extra_body"] = json!({});
    let cleared = set(&router, &first["fingerprint"], &document).await;
    assert_eq!(cleared["changed"], json!(["providers[0].extra_body"]));
    assert_eq!(fs::read(sandbox.backup()).unwrap(), original.as_bytes());
    let retained = parsed(&sandbox.path);
    assert_eq!(
        retained["providers"][0]["extra_body"],
        json!({"access_token":"extension-private"})
    );
    assert!(
        retained["providers"][0]["base_url"]
            .as_str()
            .unwrap()
            .contains("query-private")
    );
    let cleared_bytes = fs::read(&sandbox.path).unwrap();
    document["providers"][0]["base_url"] = json!("http://127.0.0.1:38441/v1/");
    let edited = set(&router, &cleared["fingerprint"], &document).await;
    assert_eq!(edited["changed"], json!(["providers[0].base_url"]));
    assert_eq!(fs::read(sandbox.backup()).unwrap(), cleared_bytes);
    let after = get(&router, "get").await;
    assert_eq!(
        after["values"]["providers"][0]["base_url"],
        "http://127.0.0.1:38441/v1/"
    );
    assert_eq!(after["values"]["providers"][0]["extra_body"], json!({}));
    assert!(
        !fs::read_to_string(&sandbox.path)
            .unwrap()
            .contains("query-private")
    );
    for (event, receipt) in events.events.lock().unwrap().iter().zip([cleared, edited]) {
        assert_eq!(event.fields["fingerprint"], receipt["fingerprint"]);
        assert_eq!(event.fields["changed"], receipt["changed"]);
    }
    sandbox.config.drain_runtime().await.unwrap();
}

#[tokio::test]
async fn provider_wide_integers_round_trip_through_settings_and_runtime_reload() {
    let sandbox = Sandbox::new(MINIMAL);
    install(&sandbox, Arc::new(Recorder::default())).await;
    let router = super::super::routes(sandbox.config.clone(), Arc::new(NoTools));
    let options = || sandbox.config.current().unwrap().provider("probe").unwrap();
    assert_eq!(options().options["max_connections"], 2000);

    for (value, expected) in [
        (Value::Null, Value::Null),
        (json!(1), json!(1)),
        (json!(1_u64 << 63), json!(1_u64 << 63)),
        (json!(u64::MAX), json!(u64::MAX)),
        (json!("+18_446_744_073_709_551_615.00"), json!(u64::MAX)),
    ] {
        let view = get(&router, "get").await;
        let mut document = view["values"].clone();
        document["providers"][0]["max_connections"] = value.clone();
        document["providers"][0]["max_tokens"] = json!(u64::MAX);
        document["providers"][0]["image_max_bytes"] = json!(u64::MAX);
        let before = fs::read(&sandbox.path).unwrap();
        let saved = set(&router, &view["fingerprint"], &document).await;
        assert_eq!(saved["ok"], true, "{saved}");
        assert_eq!(saved["reload"]["ok"], true, "{saved}");
        assert_eq!(fs::read(sandbox.backup()).unwrap(), before);
        assert_eq!(
            parsed(&sandbox.path)["providers"][0]["max_connections"],
            value
        );
        assert_eq!(
            get(&router, "get").await["fingerprint"],
            saved["fingerprint"]
        );
        assert_eq!(options().options["max_connections"], expected);
        assert_eq!(options().options["max_tokens"].as_u64(), Some(u64::MAX));
        assert_eq!(
            options().options["image_max_bytes"].as_u64(),
            Some(u64::MAX)
        );
        let (status, report) = post(&router, "/api/system/reload", json!({})).await;
        assert_eq!(status, 200);
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(options().options["max_connections"], expected);
    }

    let current = get(&router, "get").await;
    let mut document = current["values"].clone();
    let before = fs::read(&sandbox.path).unwrap();
    let backup = fs::read(sandbox.backup()).unwrap();
    for value in [
        json!(0),
        json!(-1),
        json!("9223372036854775808.01"),
        json!({"$wing::provider_integer":"18446744073709551616"}),
        json!("1e2"),
    ] {
        document["providers"][0]["max_connections"] = value;
        let rejected = set(&router, &current["fingerprint"], &document).await;
        assert_eq!(rejected["ok"], false, "{rejected}");
        assert_eq!(
            rejected["problems"][0]["path"],
            "providers[0].max_connections"
        );
    }
    assert_eq!(fs::read(&sandbox.path).unwrap(), before);
    assert_eq!(fs::read(sandbox.backup()).unwrap(), backup);
    assert_eq!(options().options["max_connections"], json!(u64::MAX));

    document["providers"][0]["max_connections"] = json!("wide-connections");
    document["providers"][0]["max_tokens"] = json!("wide-tokens");
    document["providers"][0]["image_max_bytes"] = json!("wide-image");
    let body = json!({"base":current["fingerprint"],"document":document})
        .to_string()
        .replace("\"wide-connections\"", "18446744073709551616")
        .replace("\"wide-tokens\"", "-9223372036854775809")
        .replace("\"wide-image\"", "18446744073709551617");
    let (status, saved) = request(
        &router,
        "POST",
        "/api/settings/set",
        Some("application/json"),
        body,
    )
    .await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["ok"], true, "{saved}");
    assert_eq!(saved["reload"]["ok"], true, "{saved}");
    assert_eq!(fs::read(sandbox.backup()).unwrap(), before);
    let provider = options();
    let disk = fs::read_to_string(&sandbox.path).unwrap();
    for (key, literal) in [
        ("max_connections", "18446744073709551616"),
        ("max_tokens", "-9223372036854775809"),
        ("image_max_bytes", "18446744073709551617"),
    ] {
        assert_eq!(
            super::super::provider_values::wide_literal(&provider.options[key]),
            Some(literal)
        );
        assert!(disk.contains(&format!("{key}: {literal}\n")), "{disk}");
    }
    sandbox.config.drain_runtime().await.unwrap();
}

#[tokio::test]
async fn settings_accept_deep_unknown_fields_after_full_json_validation() {
    let sandbox = Sandbox::new(MINIMAL);
    let router = settings_routes(sandbox.config.clone());
    let fingerprint = get(&router, "get").await["fingerprint"].clone();
    let mut document = minimal();
    document["unknown_root"] = json!("deep-example");
    document["providers"][0]["unknown_provider"] = json!("deep-example");
    let body = json!({"base": fingerprint, "document": document}).to_string();
    let deep = format!("{}0{}", "[".repeat(512), "]".repeat(512));
    let syntax = body.replace("\"deep-example\"", &format!("{deep}oops"));
    let (status, _) = request(
        &router,
        "POST",
        "/api/settings/set",
        Some("application/json"),
        syntax,
    )
    .await;
    assert_eq!(status, 422);
    assert_eq!(fs::read(&sandbox.path).unwrap(), MINIMAL.as_bytes());
    let valid = body.replace("\"deep-example\"", &deep);
    let (status, response) = request(
        &router,
        "POST",
        "/api/settings/set",
        Some("application/json"),
        valid,
    )
    .await;
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["ok"], true, "{response}");
    let actual = parsed(&sandbox.path);
    assert!(actual.get("unknown_root").is_none());
    assert!(actual["providers"][0].get("unknown_provider").is_none());
}

#[tokio::test]
async fn tcp_save_publishes_the_next_generation_while_previous_fleet_work_is_pending() {
    use tokio::{
        io::AsyncWriteExt,
        net::{TcpListener, TcpStream},
    };

    let sandbox = Sandbox::new(MINIMAL);
    let recorder = Arc::new(Recorder::default());
    let trace = install(&sandbox, recorder.clone()).await;
    let config = sandbox.config.clone();
    let router = settings_routes(config.clone());
    let current = get(&router, "get").await;
    let mut document = current["values"].clone();
    document["yolo"] = json!(true);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let server = tokio::spawn(crate::platform::serve(listener, router, stop.clone()));
    let (entered, release) = trace.pause_at("fleet");
    let body = json!({"base": current["fingerprint"], "document": document}).to_string();
    let mut first = TcpStream::connect(address).await.unwrap();
    first.write_all(format!("POST /api/settings/set HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(config.current().unwrap().generation(), 2);
    let first_revision = super::super::input::fingerprint(&fs::read(&sandbox.path).unwrap());
    document["steer"] = json!(false);
    let second_client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let second = tokio::spawn(async move {
        second_client
            .post(format!("http://{address}/api/settings/set"))
            .json(&json!({"base":first_revision,"document":document}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while config.current().unwrap().generation() != 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(parsed(&sandbox.path)["steer"], false);
    assert_eq!(parsed(&sandbox.backup())["yolo"], true);
    assert!(recorder.events.lock().unwrap().is_empty());
    assert!(!second.is_finished());

    drop(first);
    release.send(()).unwrap();
    let receipt = second.await.unwrap();
    assert_eq!(receipt["ok"], true, "{receipt}");
    assert_eq!(receipt["reload"]["ok"], true, "{receipt}");
    let fingerprints = recorder
        .events
        .lock()
        .unwrap()
        .iter()
        .map(|event| event.fields["fingerprint"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        fingerprints,
        [
            json!(super::super::input::fingerprint(
                &fs::read(sandbox.backup()).unwrap()
            )),
            receipt["fingerprint"].clone()
        ]
    );
    stop.cancel();
    server.await.unwrap().unwrap();
    config.shutdown().await.unwrap();
}

#[tokio::test]
async fn unrelated_edit_preserves_a_recursive_yaml_extension() {
    let initial = format!("{MINIMAL}future: &id1 [*id1]\n");
    let sandbox = Sandbox::new(&initial);
    let router = settings_routes(sandbox.config.clone());
    let mut current = get(&router, "get").await;
    assert_eq!(current["problems"], json!([]));
    current["values"]["yolo"] = json!(true);
    let receipt = set(&router, &current["fingerprint"], &current["values"]).await;
    assert_eq!(receipt["ok"], true, "{receipt}");
    assert_eq!(receipt["changed"], json!(["yolo"]));
    assert_eq!(fs::read(sandbox.backup()).unwrap(), initial.as_bytes());
    let output = fs::read_to_string(&sandbox.path).unwrap();
    assert!(output.contains("future: &id1\n  - *id1"), "{output}");
}
