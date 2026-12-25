use std::{collections::VecDeque, process::Command, sync::atomic::AtomicBool};

use axum::{
    Router,
    body::Body,
    extract::{OriginalUri, State},
    response::Response,
    routing::post,
};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, mpsc},
    task::JoinHandle,
};

use crate::{
    boundary::storage::{Database, SqliteJob},
    config, provider,
};

use super::*;

#[derive(Clone)]
struct Upstream {
    plan: Arc<Mutex<VecDeque<Reply>>>,
    seen: mpsc::UnboundedSender<(String, Value)>,
}

struct Reply {
    status: u16,
    first: String,
    rest: String,
    gate: Option<Arc<Semaphore>>,
}

impl Reply {
    fn text(text: &str, prompt: u64, cached: u64) -> Self {
        Self::complete(delta(json!({"content":text})), prompt, cached)
    }

    fn complete(first: String, prompt: u64, cached: u64) -> Self {
        Self {
            status: 200,
            first,
            rest: [
                frame(json!({"choices":[{"finish_reason":"stop"}]})),
                frame(json!({"usage": {
                    "prompt_tokens":prompt, "completion_tokens":7,
                    "prompt_tokens_details":{"cached_tokens":cached},
                }})),
                "data: [DONE]\n\n".into(),
            ]
            .concat(),
            gate: None,
        }
    }
}

fn frame(value: Value) -> String {
    format!("data: {value}\n\n")
}

fn delta(value: Value) -> String {
    frame(json!({"choices":[{"index":0,"delta":value}]}))
}

async fn reply_to_request(
    OriginalUri(uri): OriginalUri,
    State(upstream): State<Upstream>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let (route, _) = uri.path().split_once("/v1/").unwrap();
    let reply = upstream
        .plan
        .lock()
        .unwrap()
        .pop_front()
        .expect("scripted upstream request");
    upstream.seen.send((route.into(), body)).unwrap();
    let chunks = async_stream::stream! {
        yield Ok::<_, std::io::Error>(reply.first);
        if let Some(gate) = reply.gate {
            gate.acquire().await.unwrap().forget();
        }
        yield Ok(reply.rest);
    };
    Response::builder()
        .status(reply.status)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(chunks))
        .unwrap()
}

struct Server {
    port: u16,
    upstream: Upstream,
    requests: mpsc::UnboundedReceiver<(String, Value)>,
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl Server {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, requests) = mpsc::unbounded_channel();
        let upstream = Upstream {
            plan: Arc::default(),
            seen,
        };
        let router = Router::new()
            .route("/v1/chat/completions", post(reply_to_request))
            .route("/hot/v1/chat/completions", post(reply_to_request))
            .route("/v1/messages", post(reply_to_request))
            .with_state(upstream.clone());
        let stop = CancellationToken::new();
        let cancelled = stop.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(cancelled.cancelled_owned())
                .await
                .unwrap();
        });
        Self {
            port,
            upstream,
            requests,
            stop,
            task,
        }
    }

    fn replies(&self, replies: impl IntoIterator<Item = Reply>) {
        self.upstream.plan.lock().unwrap().extend(replies);
    }

    async fn next(&mut self) -> (String, Value) {
        tokio::time::timeout(Duration::from_secs(5), self.requests.recv())
            .await
            .unwrap()
            .unwrap()
    }

    async fn stop(self) {
        assert!(self.upstream.plan.lock().unwrap().is_empty());
        self.stop.cancel();
        tokio::time::timeout(Duration::from_secs(5), self.task)
            .await
            .unwrap()
            .unwrap();
    }
}

struct LedgerDb {
    path: PathBuf,
    reject: AtomicBool,
    pause: Mutex<Option<Arc<Notify>>>,
}

impl LedgerDb {
    fn init(path: PathBuf) -> Arc<Self> {
        let conn = rusqlite::Connection::open(&path).unwrap();
        let migration = include_str!("../../../../../libs/core/wing/db/migrations.py");
        for sql in migration.split("\"\"\"").skip(3).step_by(2) {
            conn.execute_batch(sql).unwrap();
        }
        Arc::new(Self {
            path,
            reject: AtomicBool::new(false),
            pause: Mutex::new(None),
        })
    }

    fn head(&self, sid: &str) -> String {
        rusqlite::Connection::open(&self.path)
            .unwrap()
            .query_row(
                "SELECT fp FROM cache_head WHERE session_id = ?",
                [sid],
                |row| row.get(0),
            )
            .unwrap()
    }
}

#[async_trait]
impl Database for LedgerDb {
    async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
        if self.reject.load(Ordering::Acquire) {
            return Err(GatewayError::new(
                ErrorKind::Unavailable,
                "test DB unavailable",
            ));
        }
        let pause = self.pause.lock().unwrap().take();
        if let Some(entered) = pause {
            entered.notify_one();
            cancel.cancelled().await;
            return Err(GatewayError::new(ErrorKind::Cancelled, "test DB cancelled"));
        }
        let path = self.path.clone();
        let token = cancel.clone();
        tokio::task::spawn_blocking(move || {
            super::super::check_cancel(&token)?;
            let mut connection = rusqlite::Connection::open(path).unwrap();
            job(&mut connection)
        })
        .await
        .unwrap()
    }
}

struct Registry;

#[async_trait]
impl ToolExecutor for Registry {
    fn resolve(&self, reference: &str) -> Result<ToolDefinition> {
        let (namespace, name) = reference.split_once('.').unwrap_or(("default", reference));
        if !matches!(name, "Write" | "Bash") {
            return Err(GatewayError::new(
                ErrorKind::NotFound,
                "test registry: unknown tool",
            ));
        }
        let mut params = vec![object(json!({"name":"command", "type":"string"}))];
        if name == "Bash" {
            params.extend([
                object(json!({"name":"mode", "type":"string", "description":"执行模式", "enum":["run","preview"], "default":"run"})),
                object(json!({"name":"labels", "type":"array", "items":"string", "required":false})),
                object(json!({"name":"metadata", "type":"array", "items":{"type":"object","properties":{"label":{"type":"string"}}}, "default":[]})),
                object(json!({"name":"timeout", "type":"number", "default":1e-7})),
            ]);
        }
        Ok(ToolDefinition {
            name: name.into(),
            namespace: namespace.into(),
            llm_name: None,
            description: format!("Declared {name}"),
            params,
            strict_args: true,
        })
    }

    async fn execute(&self, _: ToolRequest, _: CancellationToken) -> Result<ToolOutput> {
        panic!("a side request must never dispatch a tool")
    }
}

fn config_text(port: u16, path: &str, other_route: &str) -> String {
    format!(
        r#"providers:
- name: test-provider
  protocol: openai
  base_url: http://127.0.0.1:{port}{path}/v1
  api_key: probe-key
  max_retries: 1
  max_retry_delay: 0
  timeout_first_chunk: 5
  timeout_total: 5
  explicit_cache_mode: true
  reasoning_effort: low
  extra_body: {{enable_thinking: true}}
  models:
  - id: test
    name: test/full-model
    capabilities: {{vision: true}}
  - id: second
    name: test/second
    capabilities: {{vision: true}}
- name: anthropic
  protocol: anthropic
  base_url: http://127.0.0.1:{port}
  api_key: probe-key
  max_retries: 0
  models:
  - id: anthropic-aside
    name: anthropic-aside
- name: invalid-route
  protocol: openai
  base_url: '{other_route}'
  api_key: probe-key
  models:
  - id: invalid-route-model
    name: test/invalid
agents:
- name: default
  model: test
  default: true
  system_prompt: system
  tools: [Write]
"#,
    )
}

fn assert_standalone_reload(reload: config::ReloadReport) {
    assert!(!reload.ok);
    assert!(
        reload
            .results
            .iter()
            .any(|step| step.name == "config.yaml" && step.ok)
    );
    assert_eq!(
        reload
            .results
            .iter()
            .filter(|step| !step.ok)
            .map(|step| (step.name, step.detail.as_deref()))
            .collect::<Vec<_>>(),
        ["provider", "skills & rules", "log level"]
            .map(|name| (name, Some("configuration step has no runtime owner")))
    );
}

fn request(fixture: &Fixture, snapshot: AgentRequestSnapshot, id: &str) -> AsideRequest {
    AsideRequest {
        context: context(id),
        question: "  why? \n".into(),
        purpose: None,
        snapshot,
        files: Arc::new(Files(fixture.temp.path().into())),
        events: fixture.bus.clone(),
    }
}

fn session(fixture: &Fixture, settings: AgentSettings) -> AgentSession {
    AgentSession {
        session_id: SID.into(),
        settings,
        history: fixture.log.clone(),
        memory: None,
        files: Arc::new(Files(fixture.temp.path().into())),
        events: fixture.bus.clone(),
    }
}

async fn open(
    factory: &dyn AgentFactory,
    fixture: &Fixture,
    settings: AgentSettings,
) -> Box<dyn Agent> {
    factory
        .open(session(fixture, settings), &CancellationToken::new())
        .await
        .unwrap()
}

struct HydrationGate {
    history: Arc<Disk>,
    entered: Notify,
    release: Semaphore,
}

#[async_trait]
impl HistoryLog for HydrationGate {
    async fn records(
        &self,
        cancel: CancellationToken,
    ) -> Result<ResultStream<crate::boundary::storage::HistoryRecord>> {
        self.entered.notify_one();
        self.release.acquire().await.unwrap().forget();
        self.history.records(cancel).await
    }
    async fn append_records(
        &self,
        records: Vec<crate::boundary::storage::HistoryRecord>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.history.append_records(records, cancel).await
    }
    async fn read_aux(
        &self,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<crate::boundary::json::OwnedDocument>> {
        self.history.read_aux(key, cancel).await
    }
    async fn write_aux_owned(
        &self,
        key: &str,
        data: crate::boundary::json::OwnedDocument,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.history.write_aux_owned(key, data, cancel).await
    }
    async fn delete_aux(&self, key: &str, cancel: &CancellationToken) -> Result<()> {
        self.history.delete_aux(key, cancel).await
    }
    async fn seal(&self) -> Result<()> {
        self.history.seal().await
    }
}

fn without_cache_control(mut value: Value) -> Value {
    if let Some(text) = value["content"].as_str() {
        value["content"] = json!([{"type":"text", "text": text}]);
    }
    if let Some(blocks) = value["content"].as_array_mut() {
        for block in blocks {
            block.as_object_mut().unwrap().shift_remove("cache_control");
        }
    }
    value
}

fn normalized_prefix(body: &Value) -> Vec<Value> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .cloned()
        .map(without_cache_control)
        .collect()
}

#[test]
fn real_config_and_provider_loopback() {
    const CHILD: &str = "WING_ASIDE_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let mut child = Command::new(std::env::current_exe().unwrap());
        let result = child
            .args([
                "--exact",
                "agent::tests::aside_tests::real_config_and_provider_loopback",
                "--nocapture",
            ])
            .env_remove("WING_SESSION_ID")
            .env_remove("WING_MODEL_NAME")
            .env_remove("WING_WORKSPACE")
            .env(CHILD, "1")
            .env("HOME", path.join("home"))
            .env("WING_HOME", path.join("wing"))
            .env("WING_SESSIONS_PATH", path.join("sessions"))
            .env("NO_PROXY", "127.0.0.1,localhost")
            .current_dir(path)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(45), real_loopback())
                .await
                .unwrap()
        });
}

async fn real_loopback() {
    let fixture = Fixture::new(vec![]);
    let mut server = Server::start().await;
    let token = CancellationToken::new();
    let path = fixture.temp.path();
    tokio::fs::create_dir_all(std::env::var_os("HOME").unwrap())
        .await
        .unwrap();
    let core = PathBuf::from(std::env::var_os("WING_HOME").unwrap()).join("core");
    tokio::fs::create_dir_all(&core).await.unwrap();
    let config_path = core.join("config.yaml");
    tokio::fs::write(&config_path, config_text(server.port, "", "http://["))
        .await
        .unwrap();
    let boot = config::boot().await.unwrap();
    let service = boot.service;
    let previous = boot.source.snapshot().unwrap();
    assert!(Arc::ptr_eq(&previous, &boot.source.snapshot().unwrap()));
    let actual_provider = provider::new(boot.source.clone()).unwrap();
    let db = LedgerDb::init(path.join("ledger.db"));
    let cache = provider::cache_ledger(db.clone());
    let make_deps = || AgentDependencies {
        config: boot.source.clone(),
        provider: actual_provider.port.clone(),
        tools: Arc::new(Registry),
        cache: cache.clone(),
        spills: Arc::new(OptionalPorts {
            path: path.join("spill"),
            fail_spill: false,
        }),
    };
    let metrics = Arc::new(aside::Metrics::default());
    let factory: Arc<dyn AgentFactory> = Arc::new(Factory::new(
        make_deps(),
        Some(service.clone()),
        metrics.clone(),
    ));
    let refresh_factory = Factory::new(make_deps(), Some(service.clone()), Arc::default());
    tokio::fs::write(path.join("rules.md"), "prior rule 红\r\n")
        .await
        .unwrap();
    tokio::fs::create_dir(path.join("one")).await.unwrap();
    tokio::fs::write(
        path.join("one/SKILL.md"),
        "---\nname: one\ndescription: prior skill\n---\nbody",
    )
    .await
    .unwrap();
    let mut settings = settings();
    settings.workspace = Some(path.into());
    settings.rule_patterns = vec!["rules.md".into()];
    settings.skill_patterns = vec!["**/SKILL.md".into()];
    settings.model = previous.model("test").unwrap();
    settings.thinking = Some(false);
    let mut agent = open(factory.as_ref(), &fixture, settings.clone()).await;
    let refresh_fixture = Fixture::new(vec![]);
    let mut retry_runtime =
        runtime_for_refresh(refresh_factory, &refresh_fixture, settings.clone(), &token).await;
    let retry_frozen = retry_runtime.control.request_snapshot().unwrap();
    let before_invalid = agent.control().request_snapshot().unwrap();
    let mut invalid = settings.clone();
    invalid.model = previous.model("invalid-route-model").unwrap();
    let error = agent.configure(invalid, &token).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidInput);
    assert!(error.detail.contains("base_url"));
    let after_invalid = agent.control().request_snapshot().unwrap();
    assert!(Arc::ptr_eq(
        &before_invalid.prefix.messages,
        &after_invalid.prefix.messages
    ));
    assert_eq!(after_invalid.model.provider_name, "test-provider");
    let mut input = fixture.input("initial");
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(1, 1)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let png = png.into_inner();
    input.messages[0].media.push(MediaRef {
        id: "media".into(),
        mime: "image/png".into(),
        bytes: png.len() as i64,
        width: 1,
        height: 1,
        name: None,
    });
    tokio::fs::write(path.join("media"), png).await.unwrap();
    server.replies([Reply::text("main answer", 100, 0)]);
    let main = settled(agent.run_turn(input, token.clone()).await);
    assert_eq!(main["subtype"], "success", "{main:?}");
    let (_, main_body) = server.next().await;
    assert!(main_body.to_string().contains("data:image/png;base64,"));
    fixture.owner_done(&main).await;
    let before = fixture.log.all().await;
    let head = db.head(SID);
    let frozen = agent.control().request_snapshot().unwrap();
    assert_eq!(
        frozen.prefix.cache_parts[2].source.as_ref().unwrap().size,
        Some(16)
    );
    assert_eq!(
        frozen.prefix.cache_parts[3].source.as_ref().unwrap().path,
        path.join("one").to_str().unwrap()
    );
    let mut aside = Reply::complete(delta(json!({"reasoning_content":"thinking"})), 130, 100);
    aside.first.push_str(&delta(json!({"content":"final answer", "tool_calls":[{
        "index":0, "id":"ignored", "type":"function", "function":{"name":"Bash","arguments":"{}"}
    }]})));
    let gate = Arc::new(Semaphore::new(0));
    aside.rest = aside.rest.replace("\"stop\"", "\"tool_calls\"");
    aside.gate = Some(gate.clone());
    server.replies([aside]);
    let first_factory = factory.clone();
    let first_request = request(&fixture, frozen, "aside-leaf");
    let first = tokio::spawn(async move {
        first_factory
            .aside(first_request, CancellationToken::new())
            .await
    });
    let (route, old_body) = server.next().await;
    assert!(route.is_empty());
    assert_eq!(old_body["model"], main_body["model"]);
    assert_eq!(old_body["tools"], main_body["tools"]);
    assert_eq!(old_body["prompt_cache_key"], SID);
    assert_eq!(old_body["enable_thinking"], false);
    assert_eq!(old_body["reasoning_effort"], "high");
    let main_prefix = normalized_prefix(&main_body);
    let aside_prefix = normalized_prefix(&old_body);
    assert_eq!(&aside_prefix[..main_prefix.len()], &main_prefix);
    assert_eq!(aside_prefix.len(), main_prefix.len() + 2);
    assert!(
        aside_prefix
            .last()
            .unwrap()
            .to_string()
            .contains("<aside-question>\\nwhy?\\n</aside-question>")
    );
    let old_parts = agent
        .control()
        .request_snapshot()
        .unwrap()
        .prefix
        .cache_parts;
    let duplicate = factory
        .aside(
            request(
                &fixture,
                agent.control().request_snapshot().unwrap(),
                "aside-leaf",
            ),
            token.clone(),
        )
        .await
        .unwrap_err();
    assert_eq!(duplicate.kind, ErrorKind::InvalidInput);

    tokio::fs::write(path.join("rules.md"), "new rule")
        .await
        .unwrap();
    tokio::fs::write(&config_path, "providers: [")
        .await
        .unwrap();
    assert!(!service.reload().await.unwrap().ok);
    retry_runtime
        .refresh_request_configuration(None, &token)
        .await
        .unwrap();
    let kept = retry_runtime.control.request_snapshot().unwrap();
    assert!(Arc::ptr_eq(
        &kept.prefix.messages,
        &retry_frozen.prefix.messages
    ));
    assert!(Arc::ptr_eq(&previous, &boot.source.snapshot().unwrap()));
    let same_generation = service.current().unwrap().generation();
    let receipt = retry_runtime
        .session_control()
        .queue_configuration(
            context("same-generation-resources"),
            ConfigurationUpdate::Resources,
            token.clone(),
        )
        .unwrap();
    retry_runtime.take_up_configuration().await.unwrap();
    receipt.confirmed().await.unwrap();
    let installed = retry_runtime
        .session_control()
        .installed_configuration()
        .unwrap();
    assert_eq!(installed.resources.generation, Some(same_generation));
    assert!(installed.resources.system_prompt.contains("new rule"));
    let paused_log = Arc::new(HydrationGate {
        history: refresh_fixture.log.clone(),
        entered: Notify::new(),
        release: Semaphore::new(0),
    });
    let mut opening = session(&refresh_fixture, settings.clone());
    opening.history = paused_log.clone();
    let opening_factory = factory.clone();
    let open_task = tokio::spawn(async move {
        opening_factory
            .open(opening, &CancellationToken::new())
            .await
    });
    paused_log.entered.notified().await;
    tokio::fs::write(
        &config_path,
        config_text(
            server.port,
            "/hot",
            &format!("http://127.0.0.1:{}/unused", server.port),
        ),
    )
    .await
    .unwrap();
    assert_standalone_reload(service.reload().await.unwrap());
    paused_log.release.add_permits(1);
    let open_result = open_task.await.unwrap();
    assert!(matches!(open_result, Err(error) if error.kind == ErrorKind::Conflict));
    let hot = boot.source.snapshot().unwrap();
    assert!(!Arc::ptr_eq(&hot, &previous));
    assert!(Arc::ptr_eq(&hot, &boot.source.snapshot().unwrap()));
    retry_runtime
        .refresh_request_configuration(None, &token)
        .await
        .unwrap();
    let refreshed = retry_runtime.control.request_snapshot().unwrap();
    assert_ne!(
        refreshed.prefix.cache_parts[2].sha,
        retry_frozen.prefix.cache_parts[2].sha
    );
    assert_eq!(refreshed.model.model_name, retry_frozen.model.model_name);
    assert_eq!(refreshed.thinking, Some(false));
    assert_eq!(refreshed.reasoning_effort.as_deref(), Some("high"));
    assert!(Arc::ptr_eq(
        &refreshed.prefix.tools,
        &retry_frozen.prefix.tools
    ));
    cancel_preparing_configuration(&mut retry_runtime, settings.clone()).await;
    let mut large_rule_settings = settings.clone();
    let large_rule = "x".repeat(256 * 1024 + 1);
    tokio::fs::write(path.join("oversized-rule.md"), &large_rule)
        .await
        .unwrap();
    large_rule_settings.rule_patterns = vec!["oversized-rule.md".into()];
    retry_runtime
        .configure(large_rule_settings, &token)
        .await
        .unwrap();
    let large_rule_snapshot = retry_runtime.control.request_snapshot().unwrap();
    assert!(matches!(
        &large_rule_snapshot.prefix.messages[0].content,
        ModelContent::System(text) if text.contains(&large_rule)
    ));
    assert_eq!(
        large_rule_snapshot.prefix.cache_parts[2]
            .source
            .as_ref()
            .unwrap()
            .size,
        Some(large_rule.len() as u64)
    );
    Box::new(retry_runtime).close().await.unwrap();
    force_failed_switches(agent.as_mut(), &settings, &old_parts, &token).await;
    settings.model = hot.model("second").unwrap();
    settings.reasoning_effort = None;
    settings.tool_refs = vec!["Bash".into()];
    agent.configure(settings.clone(), &token).await.unwrap();
    let updated = agent.control().request_snapshot().unwrap();
    assert_ne!(updated.prefix.cache_parts[2].sha, old_parts[2].sha);
    assert!(!Arc::ptr_eq(&updated.prefix.cache_parts, &old_parts));
    let with_reminder = fixture.log.all().await;
    assert_eq!(with_reminder.len(), before.len() + 1);
    assert_eq!(&with_reminder[..before.len()], &before);
    assert_eq!(with_reminder.last().unwrap()["sender"], "system");
    gate.add_permits(1);
    let result = first.await.unwrap().unwrap();
    assert_eq!(result["content"], "final answer");
    assert_eq!(result["stop_reason"], "tool_calls");
    assert_eq!(result["tools_ignored"], json!(["Bash"]));
    assert_eq!(
        result["usage"],
        json!({"prompt_tokens":130,"completion_tokens":7,"cached_tokens":100})
    );
    assert_eq!(result["cache_verdict"], "hit");
    assert_eq!(result["cache_expected_tokens"], 100);
    assert_eq!(db.head(SID), head);
    assert_eq!(fixture.log.all().await, with_reminder);
    export_wire(&fixture, result, old_body, &old_parts);

    server.replies([Reply::text("new settings", 151, 0)]);
    let follow_up = settled(
        agent
            .run_turn(fixture.input("other-main"), token.clone())
            .await,
    );
    let (route, new_body) = server.next().await;
    assert_eq!(route, "/hot");
    assert_eq!(new_body["model"], "test/second");
    assert_eq!(new_body["prompt_cache_key"], SID);
    assert_eq!(new_body["enable_thinking"], false);
    assert_eq!(new_body["reasoning_effort"], "low");
    assert!(new_body["messages"][0].to_string().contains("new rule"));
    assert_eq!(new_body["tools"][0]["function"]["name"], "Write");
    assert!(
        new_body["messages"]
            .to_string()
            .contains("Your available tools have changed")
    );
    fixture.owner_done(&follow_up).await;
    let cache_report = cache.report(SID, 10, &token).await.unwrap();
    assert_eq!(cache_report["calls"].as_array().unwrap().len(), 3);
    assert_eq!(
        cache_report["forks"][0]["label"],
        format!("rules:{}", path.join("rules.md").display())
    );
    assert_eq!(cache_report["forks"][0]["blame"], "external");
    assert_eq!(cache_report["forks"][0]["kind"], "modify");
    failures(
        &mut server,
        &fixture,
        &factory,
        agent.as_ref(),
        &db,
        hot.model("anthropic-aside").unwrap(),
    )
    .await;
    agent.close().await.unwrap();
    let mut reopened = open(factory.as_ref(), &fixture, settings.clone()).await;
    let restored = reopened.control().request_snapshot().unwrap();
    assert_eq!(restored.prefix.messages.len(), 6);
    assert_eq!(restored.prefix.tools[0].effective_llm_name(), "Bash");
    assert_eq!(
        restored.prefix.cache_parts[2].sha,
        updated.prefix.cache_parts[2].sha
    );
    let reminder = with_reminder.last().unwrap()["content"].as_str().unwrap();
    let serialized = reminder
        .split_once("<tools>\n")
        .unwrap()
        .1
        .split_once("\n</tools>")
        .unwrap()
        .0;
    let old_tools = &new_body["tools"];
    assert_eq!(old_tools[0]["function"]["name"], "Write");
    server.replies([Reply::text("after reopen", 75, 0)]);
    let reopened_result = settled(
        reopened
            .run_turn(fixture.input("after-reopen"), token.clone())
            .await,
    );
    fixture.owner_done(&reopened_result).await;
    let (_, reopened_body) = server.next().await;
    let actual_schema = &reopened_body["tools"][0];
    assert_eq!(
        serde_json::from_str::<Value>(serialized).unwrap(),
        *actual_schema
    );
    if let Some(path) = std::env::var_os("WING_ASIDE_WIRE_SAMPLE") {
        std::fs::write(
            PathBuf::from(path).with_file_name("tool-switch.json"),
            json!({
                "reminder": reminder, "definition": Registry.resolve("Bash").unwrap().params,
                "frozen_body": new_body, "reopened_body": reopened_body,
            })
            .to_string(),
        )
        .unwrap();
    }
    reopened.close().await.unwrap();
    live_turn_and_sides(&mut server, &factory, &fixture, db.as_ref()).await;
    assert_eq!(
        metrics.snapshot("btw"),
        aside::Counts {
            started: 11,
            success: 7,
            error: 2,
            cancelled: 2
        }
    );
    assert_eq!(metrics.snapshot("dream").started, 0);
    assert_eq!(metrics.snapshot("other").started, 0);
    let fault_fixture = Fixture::new(vec![]);
    let mut live = open(factory.as_ref(), &fault_fixture, settings).await;
    let good = tokio::fs::read_to_string(&config_path).await.unwrap();
    let route = format!("http://127.0.0.1:{}/hot/v1", server.port);
    tokio::fs::write(&config_path, good.replacen(&route, "'http://['", 1))
        .await
        .unwrap();
    assert_standalone_reload(service.reload().await.unwrap());
    server.replies([Reply::text("resident answer", 25, 0)]);
    let old = settled(
        live.run_turn(fault_fixture.input("retained-pool"), token.clone())
            .await,
    );
    assert_eq!(old["result"], "resident answer");
    assert_eq!(server.next().await.0, "/hot");
    fault_fixture.owner_done(&old).await;

    tokio::fs::write(
        &config_path,
        good.replacen(&route, &format!("http://127.0.0.1:{}/v1", server.port), 1),
    )
    .await
    .unwrap();
    assert_standalone_reload(service.reload().await.unwrap());
    server.replies([Reply::text("switched answer", 25, 0)]);
    let new = settled(
        live.run_turn(fault_fixture.input("switched-pool"), token.clone())
            .await,
    );
    assert_eq!(new["result"], "switched answer");
    assert!(server.next().await.0.is_empty());
    fault_fixture.owner_done(&new).await;

    let snapshot = live.control().request_snapshot().unwrap();
    let rows = fault_fixture.log.all().await;
    *fault_fixture.bus.reject.lock().unwrap() = Some("aside_done");
    server.replies([Reply::text("answer with rejected terminal", 30, 0)]);
    let error = factory
        .aside(
            request(&fault_fixture, snapshot, "terminal-rejected"),
            token.clone(),
        )
        .await
        .unwrap_err();
    assert_eq!(server.next().await.0, "");
    assert_eq!(error.kind, ErrorKind::Lagged);
    assert!(error.detail.contains("terminal event"));
    assert_eq!(metrics.snapshot("btw").started, 12);
    assert_eq!(metrics.snapshot("btw").error, 3);
    assert_eq!(metrics.snapshot("btw").success, 7);
    assert_eq!(fault_fixture.log.all().await, rows);
    assert!(
        event_rows(&fault_fixture, "terminal-rejected")
            .iter()
            .all(|event| event["type"] != "aside_done" && event["type"] != "aside_failed")
    );
    live.close().await.unwrap();
    actual_provider.shutdown.shutdown().await.unwrap();
    server.stop().await;
}

async fn force_failed_switches(
    agent: &mut dyn Agent,
    settings: &AgentSettings,
    parts: &Arc<[crate::boundary::model::CachePart]>,
    token: &CancellationToken,
) {
    let old = agent.control().request_snapshot().unwrap();
    let mut collision = settings.clone();
    collision.tool_refs = vec!["Write".into(), "remote.Write".into()];
    let error = agent.configure(collision, token).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidInput);
    assert!(error.detail.contains("LLM name collision"));

    let mut unknown = settings.clone();
    unknown.tool_refs = vec!["Missing".into()];
    assert!(
        agent
            .configure(unknown, token)
            .await
            .unwrap_err()
            .detail
            .contains("cannot resolve tool reference")
    );

    let mut inconsistent = settings.clone();
    inconsistent.model.model_name = "different binding".into();
    assert!(
        agent
            .configure(inconsistent, token)
            .await
            .unwrap_err()
            .detail
            .contains("model binding")
    );

    let mut bad_workspace = settings.clone();
    bad_workspace.workspace = Some(settings.workspace.as_ref().unwrap().join("rules.md"));
    assert_eq!(
        agent
            .configure(bad_workspace, token)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert_eq!(
        agent
            .configure(settings.clone(), &cancelled)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );

    let kept = agent.control().request_snapshot().unwrap();
    assert!(Arc::ptr_eq(parts, &kept.prefix.cache_parts));
    assert!(Arc::ptr_eq(&old.prefix.messages, &kept.prefix.messages));
    assert!(Arc::ptr_eq(&old.prefix.tools, &kept.prefix.tools));
    assert_eq!(kept.model.model_name, old.model.model_name);
}

fn event_rows(fixture: &Fixture, id: &str) -> Vec<Document> {
    fixture
        .bus
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| event.request_id == id)
        .map(event_payload)
        .collect()
}

fn export_wire(
    fixture: &Fixture,
    response: Document,
    body: Value,
    parts: &[crate::boundary::model::CachePart],
) {
    let events = event_rows(fixture, "aside-leaf");
    assert_eq!(
        events
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["aside_started", "aside_delta", "aside_delta", "aside_done"]
    );
    assert_eq!(events[1]["kind"], "reasoning");
    assert_eq!(events[2]["kind"], "text");
    assert_eq!(events[3]["reasoning_content"], "thinking");
    assert_eq!(events[3]["content"], response["content"]);
    if let Some(output) = std::env::var_os("WING_ASIDE_WIRE_SAMPLE") {
        let parts = parts.iter().map(|part| json!({
            "label": part.label, "sha": part.sha, "chars": part.chars,
            "src": part.source.as_ref().map(|src| json!({"path":src.path,"mtime":src.mtime,"size":src.size})),
        })).collect::<Vec<_>>();
        std::fs::write(
            output,
            serde_json::to_vec_pretty(
                &json!({"events":events,"response":response,"body":body,"parts":parts}),
            )
            .unwrap(),
        )
        .unwrap();
    }
}

async fn failures(
    server: &mut Server,
    fixture: &Fixture,
    factory: &Arc<dyn AgentFactory>,
    agent: &dyn Agent,
    db: &LedgerDb,
    anthropic_model: ModelBinding,
) {
    let token = CancellationToken::new();
    let snapshot = || agent.control().request_snapshot().unwrap();
    let history = fixture.log.all().await;
    let head = db.head(SID);
    let bad_id = factory
        .aside(request(fixture, snapshot(), "bad id"), token.clone())
        .await
        .unwrap_err();
    assert_eq!(bad_id.kind, ErrorKind::InvalidInput);
    let mut empty = request(fixture, snapshot(), "empty");
    empty.question = " \u{1f}\n".into();
    assert_eq!(
        factory.aside(empty, token.clone()).await.unwrap_err().kind,
        ErrorKind::InvalidInput
    );
    assert!(event_rows(fixture, "empty").is_empty());

    let tool_only = delta(
        json!({"tool_calls":[{"index":0,"id":"tool-only","function":{"name":"Bash","arguments":"{}"}}]}),
    );
    let broken = Reply {
        status: 200,
        first: frame(
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"truncated"}}),
        ),
        rest: String::new(),
        gate: None,
    };
    let mut transport = Reply::text("should not be exposed", 0, 0);
    transport.status = 503;
    let mut only_call = Reply::complete(tool_only, 30, 0);
    only_call.rest = only_call.rest.replace("\"stop\"", "\"tool_calls\"");
    server.replies([
        only_call,
        broken,
        transport,
        Reply::text("after retry", 170, 151),
    ]);
    for (id, expected) in [
        ("only-tool", "attempted tool calls (Bash)"),
        ("broken", "terminal event"),
    ] {
        let mut frozen = snapshot();
        if id == "broken" {
            frozen.model = anthropic_model.clone();
        }
        let failure = factory
            .aside(request(fixture, frozen, id), token.clone())
            .await
            .unwrap_err();
        assert_eq!(failure.kind, ErrorKind::Internal);
        assert!(failure.detail.contains(expected), "{failure}");
        assert!(
            event_rows(fixture, id).last().unwrap()["message"]
                .as_str()
                .unwrap()
                .contains(expected)
        );
        server.next().await;
    }
    let retry = factory
        .aside(request(fixture, snapshot(), "retry"), token.clone())
        .await
        .unwrap();
    assert_eq!(retry["content"], "after retry");
    assert_eq!(server.next().await, server.next().await);
    let rows = event_rows(fixture, "retry");
    let notices: Vec<_> = rows
        .iter()
        .filter(|event| event["type"] == "notice")
        .collect();
    assert_eq!(notices.len(), 1);
    let notice = notices[0];
    assert_eq!(notice["attempt"], 1);
    assert_eq!(notice["max_attempts"], 1);
    assert_eq!(notice["retry_in_s"], 0.0);
    let message = notice["message"].as_str().unwrap();
    assert!(message.contains("503"));
    assert!(!message.contains("should not be exposed"));
    assert_eq!(db.head(SID), head);
    assert_eq!(
        event_rows(fixture, "retry")
            .iter()
            .filter(|event| event["type"] == "aside_started")
            .count(),
        1
    );

    let hold = Arc::new(Semaphore::new(0));
    let mut slow = Reply::text("partial", 170, 151);
    slow.gate = Some(hold.clone());
    server.replies([slow]);
    let cancel = CancellationToken::new();
    let caller = factory.clone();
    let stopping = cancel.clone();
    let input = request(fixture, snapshot(), "cancel-stream");
    let task = tokio::spawn(async move { caller.aside(input, stopping).await });
    server.next().await;
    wait_event(fixture, "cancel-stream", "aside_delta").await;
    cancel.cancel();
    assert_eq!(task.await.unwrap().unwrap_err().kind, ErrorKind::Cancelled);
    assert_eq!(
        event_rows(fixture, "cancel-stream").last().unwrap()["message"],
        "interrupted"
    );
    hold.add_permits(1);

    let cache_entered = Arc::new(Notify::new());
    *db.pause.lock().unwrap() = Some(cache_entered.clone());
    server.replies([Reply::text("already done", 170, 151)]);
    let cancel = CancellationToken::new();
    let caller = factory.clone();
    let stopping = cancel.clone();
    let input = request(fixture, snapshot(), "cancel-ledger");
    let task = tokio::spawn(async move { caller.aside(input, stopping).await });
    server.next().await;
    cache_entered.notified().await;
    cancel.cancel();
    let result = task.await.unwrap().unwrap();
    assert_eq!(result["content"], "already done");
    assert!(result["cache_expected_tokens"].is_null());
    assert_eq!(
        event_rows(fixture, "cancel-ledger").last().unwrap()["type"],
        "aside_done"
    );

    let cache_entered = Arc::new(Notify::new());
    *db.pause.lock().unwrap() = Some(cache_entered.clone());
    server.replies([Reply::text("answer after receiver drops", 170, 151)]);
    let caller = factory.clone();
    let input = request(fixture, snapshot(), "drop-ledger");
    let task = tokio::spawn(async move { caller.aside(input, CancellationToken::new()).await });
    server.next().await;
    cache_entered.notified().await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    wait_event(fixture, "drop-ledger", "aside_done").await;
    let done = event_rows(fixture, "drop-ledger").pop().unwrap();
    assert_eq!(done["content"], "answer after receiver drops");
    assert!(!done.contains_key("cache_expected_tokens"));

    db.reject.store(true, Ordering::Release);
    server.replies([Reply::text("ledger unavailable", 170, 151)]);
    let retained = factory
        .aside(request(fixture, snapshot(), "ledger-fault"), token)
        .await
        .unwrap();
    server.next().await;
    db.reject.store(false, Ordering::Release);
    assert_eq!(retained["content"], "ledger unavailable");
    assert_eq!(retained["cache_verdict"], "");
    let events = event_rows(fixture, "ledger-fault");
    assert_eq!(events[events.len() - 2]["type"], "notice");
    assert_eq!(events.last().unwrap()["type"], "aside_done");
    assert_eq!(db.head(SID), head);
    assert_eq!(fixture.log.all().await, history);
}

async fn wait_event(fixture: &Fixture, id: &str, kind: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let changed = fixture.bus.changed.notified();
            if event_rows(fixture, id)
                .iter()
                .any(|event| event["type"] == kind)
            {
                break;
            }
            changed.await;
        }
    })
    .await
    .unwrap();
}

async fn live_turn_and_sides(
    server: &mut Server,
    factory: &Arc<dyn AgentFactory>,
    fixture: &Fixture,
    db: &LedgerDb,
) {
    let token = CancellationToken::new();
    let mut settings = settings();
    settings.thinking = None;
    settings.reasoning_effort = None;
    let mut agent = open(factory.as_ref(), fixture, settings).await;
    let control = agent.control();
    let gate = Arc::new(Semaphore::new(0));
    let mut held = Reply::text("main after sides", 200, 0);
    held.gate = Some(gate.clone());
    server.replies([held]);
    let input = fixture.input("main-held");
    let main = tokio::spawn(async move {
        let outcome = agent.run_turn(input, CancellationToken::new()).await;
        (agent, outcome)
    });
    let (_, main_body) = server.next().await;
    assert!(main_body["enable_thinking"].as_bool().unwrap());
    let before = fixture.log.all().await;
    let head = db.head(SID);
    let hold_side = Arc::new(Semaphore::new(0));
    let mut held_side = Reply::text("first side", 190, 0);
    held_side.gate = Some(hold_side.clone());
    server.replies([held_side, Reply::text("second side", 191, 0)]);
    let side_factory = factory.clone();
    let frozen = control.request_snapshot().unwrap();
    let first_input = request(fixture, frozen, "first-side-inflight");
    let first = tokio::spawn(async move {
        side_factory
            .aside(first_input, CancellationToken::new())
            .await
    });
    let (_, first_body) = server.next().await;
    let second_input = request(
        fixture,
        control.request_snapshot().unwrap(),
        "second-side-inflight",
    );
    let second = factory.aside(second_input, token).await.unwrap();
    let (_, second_body) = server.next().await;
    assert_eq!(second["content"], "second side");
    assert_eq!(first_body, second_body);
    let mut side_prefix = normalized_prefix(&first_body);
    side_prefix.pop().unwrap();
    assert_eq!(side_prefix, normalized_prefix(&main_body));
    assert_last_cache_marker(&main_body);
    assert_last_cache_marker(&first_body);
    assert!(!main.is_finished());
    assert!(!first.is_finished());
    assert_eq!(fixture.log.all().await, before);
    assert_eq!(db.head(SID), head);

    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    hold_side.add_permits(1);
    assert_eq!(
        event_rows(fixture, "first-side-inflight").last().unwrap()["type"],
        "aside_failed"
    );
    server.replies([Reply::text("replacement side", 192, 0)]);
    let reused = request(
        fixture,
        control.request_snapshot().unwrap(),
        "first-side-inflight",
    );
    let result = factory
        .aside(reused, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result["content"], "replacement side");
    server.next().await;
    gate.add_permits(1);
    let (agent, outcome) = main.await.unwrap();
    assert_eq!(settled(outcome)["result"], "main after sides");
    agent.close().await.unwrap();
}

async fn runtime_for_refresh(
    factory: Factory,
    fixture: &Fixture,
    settings: AgentSettings,
    cancel: &CancellationToken,
) -> Runtime {
    factory
        .open_runtime(session(fixture, settings), None, cancel)
        .await
        .unwrap()
}

fn assert_last_cache_marker(body: &Value) {
    let messages = body["messages"].as_array().unwrap();
    let marked: Vec<_> = messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            message["content"]
                .as_array()
                .is_some_and(|blocks| {
                    blocks
                        .iter()
                        .any(|block| block.get("cache_control").is_some())
                })
                .then_some(index)
        })
        .collect();
    assert_eq!(marked, [messages.len() - 1]);
}

struct PausedResources {
    entered: Notify,
}

#[async_trait]
impl crate::boundary::config::ResourceSource for PausedResources {
    type Resources = config::Resources;

    async fn load_resources(
        self: Arc<Self>,
        _: Option<PathBuf>,
        _: Vec<String>,
        _: Vec<String>,
    ) -> Result<Self::Resources> {
        self.entered.notify_one();
        std::future::pending().await
    }
}

async fn cancel_preparing_configuration(runtime: &mut Runtime, mut settings: AgentSettings) {
    settings.append_system_prompt = Some("uninstalled".into());
    let gate = Arc::new(PausedResources {
        entered: Notify::new(),
    });
    let source = runtime.factory.resources.replace(gate.clone());
    let control = runtime.control.clone();
    let previous = control.request_snapshot().unwrap();
    let cancel = CancellationToken::new();
    {
        let mut preparation =
            Box::pin(runtime.refresh_request_configuration(Some(settings), &cancel));
        tokio::select! {
            () = gate.entered.notified() => {},
            result = &mut preparation => panic!("preparation did not reach resource loading: {result:?}"),
        }
        cancel.cancel();
        assert_eq!(preparation.await.unwrap_err().kind, ErrorKind::Cancelled);
    }
    runtime.factory.resources = source;
    assert!(Arc::ptr_eq(
        &control.request_snapshot().unwrap().prefix.messages,
        &previous.prefix.messages
    ));
    runtime
        .refresh_request_configuration(None, &CancellationToken::new())
        .await
        .unwrap();
}
