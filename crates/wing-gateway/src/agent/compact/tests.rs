use std::{collections::HashMap, sync::atomic::AtomicBool};

use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::*;
use crate::agent::compact::{
    CompactionSignal, ContextStats, HistoryOwner, RefreshCause, RefreshCut, TailUpdate,
    new_with_history_owner,
};
use crate::boundary::storage::{Database, SqliteJob};

const TIMEOUT: Duration = Duration::from_secs(10);
const AUX: &str = "pending_compact";

struct Gate {
    entered: Notify,
    release: Semaphore,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            entered: Notify::new(),
            release: Semaphore::new(0),
        }
    }
}

impl Gate {
    async fn block(&self) {
        self.entered.notify_one();
        tokio::time::timeout(TIMEOUT, self.release.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
    }

    async fn wait(&self) {
        tokio::time::timeout(TIMEOUT, self.entered.notified())
            .await
            .unwrap();
    }

    fn allow(&self) {
        self.release.add_permits(1);
    }
}

struct ObservedDisk {
    disk: Arc<Disk>,
    reads: AtomicUsize,
    write_gate: Mutex<Option<Arc<Gate>>>,
    aux_written: Notify,
    fail_unlink: AtomicBool,
    fail_write_aux: AtomicBool,
    fail_discard_marker: AtomicBool,
    torn_rows: AtomicUsize,
}

impl ObservedDisk {
    fn new(disk: Arc<Disk>) -> Self {
        Self {
            disk,
            reads: AtomicUsize::new(0),
            write_gate: Mutex::new(None),
            aux_written: Notify::new(),
            fail_unlink: AtomicBool::new(false),
            fail_write_aux: AtomicBool::new(false),
            fail_discard_marker: AtomicBool::new(false),
            torn_rows: AtomicUsize::new(0),
        }
    }

    async fn pending(&self) -> Document {
        tokio::time::timeout(TIMEOUT, self.aux_written.notified())
            .await
            .unwrap();
        self.read_aux(AUX, &CancellationToken::new())
            .await
            .unwrap()
            .unwrap()
    }
}

#[async_trait]
impl HistoryLog for ObservedDisk {
    async fn records(&self, cancel: CancellationToken) -> Result<ResultStream<Document>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.disk.records(cancel).await
    }

    async fn append(&self, records: Vec<Document>, cancel: &CancellationToken) -> Result<()> {
        let gate = if records[0]
            .get("sender")
            .is_some_and(|sender| sender == "compaction")
        {
            self.write_gate.lock().unwrap().take()
        } else {
            None
        };
        if records[0]
            .get("sender")
            .is_some_and(|sender| sender == "compaction")
        {
            let kept = self.torn_rows.swap(0, Ordering::SeqCst);
            if kept > 0 {
                assert!(kept < records.len());
                self.disk
                    .append(records.into_iter().take(kept).collect(), cancel)
                    .await?;
                return Err(GatewayError::new(
                    ErrorKind::WriteUncertain,
                    "test disk retained a prefix of a compact batch",
                ));
            }
        }
        self.disk.append(records, cancel).await?;
        if let Some(gate) = gate {
            gate.block().await;
        }
        Ok(())
    }

    async fn read_aux(&self, key: &str, cancel: &CancellationToken) -> Result<Option<Document>> {
        self.disk.read_aux(key, cancel).await
    }

    async fn write_aux(&self, key: &str, data: Document, cancel: &CancellationToken) -> Result<()> {
        if key == AUX
            && data.contains_key("discarded")
            && self.fail_discard_marker.load(Ordering::SeqCst)
        {
            return Err(GatewayError::new(
                ErrorKind::Internal,
                "test discard replacement cannot be written",
            ));
        }
        self.disk.write_aux(key, data, cancel).await?;
        if key == AUX
            && !self
                .disk
                .read_aux(AUX, cancel)
                .await?
                .unwrap()
                .contains_key("discarded")
            && self.fail_write_aux.swap(false, Ordering::SeqCst)
        {
            return Err(GatewayError::new(
                ErrorKind::WriteUncertain,
                "test aux acknowledgement lost after fsync",
            ));
        }
        Ok(())
    }

    async fn delete_aux(&self, key: &str, cancel: &CancellationToken) -> Result<()> {
        if key == AUX && self.fail_unlink.load(Ordering::SeqCst) {
            let directory = self.disk.path.parent().unwrap();
            return tokio::fs::remove_file(directory).await.map_err(io_error);
        }
        self.disk.delete_aux(key, cancel).await?;
        if key == "pending_compact_write" {
            self.aux_written.notify_one();
        }
        Ok(())
    }

    async fn seal(&self) -> Result<()> {
        Ok(())
    }
}

struct RefreshOwner {
    log: Arc<Disk>,
    bus: Arc<Bus>,
    terminal: Mutex<Vec<Document>>,
    reopen: AtomicBool,
    recovered_tip: Mutex<Option<String>>,
    pending: Mutex<Vec<String>>,
    cuts: Mutex<Vec<(RefreshCut, Vec<String>)>>,
    stats: Mutex<Vec<ContextStats>>,
    signals: Mutex<Vec<(&'static str, &'static str)>>,
    refresh_gate: Mutex<Option<Arc<Gate>>>,
    fail_refresh: AtomicBool,
}

impl RefreshOwner {
    fn new(fixture: &Fixture) -> Self {
        Self {
            log: fixture.log.clone(),
            bus: fixture.bus.clone(),
            terminal: Mutex::new(Vec::new()),
            reopen: AtomicBool::new(false),
            recovered_tip: Mutex::new(None),
            pending: Mutex::new(Vec::new()),
            cuts: Mutex::new(Vec::new()),
            stats: Mutex::new(Vec::new()),
            signals: Mutex::new(Vec::new()),
            refresh_gate: Mutex::new(None),
            fail_refresh: AtomicBool::new(false),
        }
    }

    async fn done(&self, fixture: &Fixture, payload: &Document) {
        fixture.owner_done(payload).await;
        let done = fixture.log.all().await.pop();
        self.terminal.lock().unwrap().extend(done);
    }
}

#[async_trait]
impl HistoryOwner for RefreshOwner {
    async fn confirmed_tail(
        &self,
        session_id: &str,
        _: usize,
        tip: Option<&str>,
        _: &CancellationToken,
    ) -> Result<TailUpdate> {
        assert_eq!(session_id, SID);
        if self.reopen.swap(false, Ordering::SeqCst) {
            return Ok(TailUpdate::Reopen);
        }
        let next = std::mem::take(&mut *self.terminal.lock().unwrap());
        if let Some(document) = next.first() {
            assert_eq!(document["parent_uuid"].as_str(), tip);
        }
        Ok(TailUpdate::Events(next))
    }

    async fn recovered_compaction(
        &self,
        _: &str,
        tip: Option<&str>,
        rejected: &[String],
    ) -> Result<()> {
        assert!(!rejected.is_empty());
        *self.recovered_tip.lock().unwrap() = tip.map(str::to_owned);
        Ok(())
    }

    fn context_opened(&self, session: &str, stats: &ContextStats) {
        assert_eq!(session, SID);
        self.stats.lock().unwrap().push(ContextStats { ..*stats });
    }

    fn compaction_observed(&self, _: &str, mode: &'static str, signal: CompactionSignal<'_>) {
        let stage = match signal {
            CompactionSignal::Started => "started",
            CompactionSignal::Generation { outcome, .. }
            | CompactionSignal::Finished(outcome)
            | CompactionSignal::Output(outcome) => outcome,
            CompactionSignal::Applied { .. } => "fact",
        };
        self.signals.lock().unwrap().push((mode, stage));
    }

    async fn refresh(&self, cut: RefreshCut) -> Result<()> {
        let durable = self.log.all().await;
        assert_eq!(
            durable.last().and_then(|record| record["uuid"].as_str()),
            cut.confirmed_tip.as_deref()
        );
        for id in &cut.committed_input_ids {
            assert!(self.bus.events.lock().unwrap().iter().any(|event| {
                event.kind == "user_message_committed"
                    && event.fields["origin_request_ids"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|value| value == id)
            }));
        }
        let pending = {
            let mut pending = self.pending.lock().unwrap();
            pending.retain(|id| !cut.committed_input_ids.contains(id));
            pending.clone()
        };
        self.cuts.lock().unwrap().push((cut, pending));
        let gate = self.refresh_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.block().await;
        }
        if self.fail_refresh.swap(false, Ordering::SeqCst) {
            return Err(GatewayError::new(
                ErrorKind::Unavailable,
                "test owner refresh rejected",
            ));
        }
        Ok(())
    }
}

fn session(
    fixture: &Fixture,
    log: Arc<dyn HistoryLog>,
    mut settings: AgentSettings,
) -> AgentSession {
    settings.workspace = Some(fixture.temp.path().to_owned());
    AgentSession {
        session_id: SID.into(),
        settings,
        history: log,
        files: Arc::new(Files(fixture.temp.path().to_owned())),
        events: fixture.bus.clone(),
        memory: None,
    }
}

fn disk_config(fixture: &Fixture, owner: Arc<RefreshOwner>) -> Arc<dyn AgentFactory> {
    let ports = Arc::new(OptionalPorts {
        path: fixture.temp.path().join("spill.txt"),
        fail_spill: false,
    });
    new_with_history_owner(
        AgentDependencies {
            config: Arc::new(Config(object(json!({"steer": true, "retries": 1})))),
            provider: fixture.provider.clone(),
            tools: fixture.tools.clone(),
            cache: ports.clone(),
            spills: ports,
        },
        owner,
    )
}

fn storage_user(body: &str, sender: Option<&str>) -> Document {
    message_record("user", object(json!({"content": body, "sender": sender})))
}

fn storage_assistant(body: &str, calls: Vec<ContentBlock>, tokens: u64) -> Document {
    let blocks = std::iter::once(ContentBlock::Text(body.into()))
        .chain(calls)
        .collect::<Vec<_>>();
    message_record(
        "assistant",
        object(
            json!({"content_blocks": blocks_value(&blocks), "stop_reason": "stop", "usage": {"prompt_tokens": tokens}}),
        ),
    )
}

async fn seed(log: &Disk, mut rows: Vec<Document>) -> Vec<Document> {
    let mut prev: Option<Value> = None;
    for row in &mut rows {
        if let Some(id) = prev.take() {
            row.insert("parent_uuid".into(), id);
        }
        prev = Some(row["uuid"].clone());
    }
    log.append(rows.clone(), &CancellationToken::new())
        .await
        .unwrap();
    rows
}

struct Db(Mutex<rusqlite::Connection>);

#[async_trait]
impl Database for Db {
    async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
        check_cancel(cancel)?;
        tokio::task::block_in_place(|| job(&mut self.0.lock().unwrap()))
    }
}

impl Db {
    fn open(path: &Path) -> Arc<Self> {
        let conn = rusqlite::Connection::open(path).unwrap();
        let migrations = include_str!("../../../../../libs/core/wing/db/migrations.py");
        for sql in migrations.split("\"\"\"").skip(3).step_by(2) {
            conn.execute_batch(sql).unwrap();
        }
        Arc::new(Self(Mutex::new(conn)))
    }
}

enum Reply {
    Complete(&'static str, u64),
    Overflow,
    StreamOverflow { draft: bool },
    Fail,
    Gate(Arc<Gate>, &'static str),
}

#[derive(Default)]
struct Upstream {
    scripts: Mutex<HashMap<(String, bool), VecDeque<Reply>>>,
    requests: Mutex<Vec<(HeaderMap, Value)>>,
}

impl Upstream {
    fn script(&self, model: &str, stream: bool, replies: Vec<Reply>) {
        assert!(
            self.scripts
                .lock()
                .unwrap()
                .insert((model.into(), stream), replies.into())
                .is_none()
        );
    }

    fn requests_for(&self, model: &str) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, body)| body["model"] == model)
            .map(|(_, body)| body.clone())
            .collect()
    }
}

async fn upstream(
    State(upstream): State<Arc<Upstream>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let model = body["model"].as_str().unwrap();
    let stream = body["stream"].as_bool().unwrap();
    upstream
        .requests
        .lock()
        .unwrap()
        .push((headers, body.clone()));
    let reply = upstream
        .scripts
        .lock()
        .unwrap()
        .get_mut(&(model.into(), stream))
        .and_then(VecDeque::pop_front);
    let (text, input) = match reply {
        Some(Reply::Complete(text, input)) => (text, input),
        Some(Reply::Gate(gate, body)) => {
            gate.block().await;
            (body, 19)
        }
        Some(Reply::Overflow) => return (StatusCode::BAD_REQUEST, Json(json!({"error":{"code":"context_length_exceeded","message":"maximum context length exceeded"}}))).into_response(),
        Some(Reply::StreamOverflow { draft }) => {
            let discarded = if draft { "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"draft from old attempt\"}}]}\n\n" } else { "" };
            let error = json!({"error":{"code":"context_length_exceeded","message":"context length exceeded"}});
            return Response::builder().header("content-type", "text/event-stream")
                .body(Body::from(format!("{discarded}data: {error}\n\n"))).unwrap();
        }
        Some(Reply::Fail) | None => return (StatusCode::INTERNAL_SERVER_ERROR, "synthetic upstream fault").into_response(),
    };
    if model == "anthropic" {
        let output = if input == 0 { 0 } else { 7 };
        return Json(json!({"type":"message","id":"upstream", "model":model,"role":"assistant", "content":[{"type":"text","text":text}], "usage":{"input_tokens":input,"output_tokens":output},"stop_reason":"end_turn"})).into_response();
    }
    if stream {
        let frames = [
            json!({"model":model,"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}),
            json!({"model":model,"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":input,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":4}}}),
        ];
        let events = frames
            .iter()
            .map(|frame| format!("data: {frame}\n\n"))
            .collect::<String>();
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from(format!("{events}data: [DONE]\n\n")))
            .unwrap()
    } else {
        Json(json!({"model":model, "choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}],"usage":{"prompt_tokens":input,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":4}}})).into_response()
    }
}

const LOOPBACK_CHILD: &str = "WING_S4_COMPACT_LOOPBACK_SANDBOX";

#[test]
fn real_config_provider_compaction_loopback() {
    if let Some(root) = std::env::var_os(LOOPBACK_CHILD) {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(real_loopback(PathBuf::from(root)));
        return;
    }
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    std::fs::create_dir_all(root.join("wing/core")).unwrap();
    std::fs::create_dir_all(root.join("home")).unwrap();
    let mut process = std::process::Command::new(std::env::current_exe().unwrap());
    process
        .args([
            "--exact",
            "agent::tests::compaction::real_config_provider_compaction_loopback",
            "--nocapture",
        ])
        .env(LOOPBACK_CHILD, root)
        .env("HOME", root.join("home"))
        .env("WING_HOME", root.join("wing"))
        .env("WING_SESSIONS_PATH", root.join("sessions"))
        .env_remove("WING_SESSION_ID")
        .env_remove("WING_WORKSPACE")
        .env_remove("WING_MODEL_NAME");
    assert!(process.status().unwrap().success());
    if let Some(evidence) = std::env::var_os("WING_S4_EVIDENCE") {
        let evidence = PathBuf::from(evidence);
        for file in [
            "real-compaction.jsonl",
            "real-events.json",
            "real-pending.json",
            "real-requests.json",
            "real-cache.json",
            "real-compact.db",
        ] {
            std::fs::copy(root.join(file), evidence.join(file)).unwrap();
        }
    }
}

async fn real_loopback(root: PathBuf) {
    let upstream_state = Arc::new(Upstream::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let server = tokio::spawn(
        axum::serve(
            listener,
            Router::new()
                .route("/v1/chat/completions", post(upstream))
                .route("/v1/messages", post(upstream))
                .with_state(upstream_state.clone()),
        )
        .with_graceful_shutdown(stop.clone().cancelled_owned())
        .into_future(),
    );
    tokio::fs::write(
        root.join("wing/core/config.yaml"),
        format!(
            r#"
providers:
- name: openai
  protocol: openai
  base_url: http://{addr}/v1
  api_key: compact-test-key
  max_retries: 0
  max_retry_delay: 0
  timeout_total: 10
  models:
  - name: early
    context_window_tokens: 100
    keep_recent_tokens: 30
  - name: overflow
  - name: bad
  - name: sse-clear
  - name: sse-draft
  - name: sse-draft-no-owner
- name: anthropic
  protocol: anthropic
  base_url: http://{addr}
  api_key: compact-test-key
  max_retries: 0
  models:
  - name: anthropic
agents:
- name: compact
  model: early
  default: true
  system_prompt: frozen system
  tools: []
"#
        ),
    )
    .await
    .unwrap();
    let boot = crate::config::boot().await.unwrap();
    let config = boot.source.snapshot().unwrap();
    let provider = crate::provider::new(boot.source.clone()).unwrap();
    let db = Db::open(&root.join("real-compact.db"));
    let ledger = crate::provider::cache_ledger(db.clone());
    let fixture = Fixture::new(Vec::new());
    let log = Arc::new(ObservedDisk::new(fixture.log.clone()));
    let owner = Arc::new(RefreshOwner::new(&fixture));
    let ports = Arc::new(OptionalPorts {
        path: root.join("spill"),
        fail_spill: false,
    });
    let factory = new_with_history_owner(
        AgentDependencies {
            config: boot.source.clone(),
            provider: provider.port.clone(),
            tools: fixture.tools.clone(),
            cache: ledger.clone(),
            spills: ports,
        },
        owner.clone(),
    );
    let mut opts = settings();
    opts.model = config.model("early").unwrap();
    opts.system_prompt = config.template(None).unwrap().system_prompt;
    opts.thinking = None;
    opts.reasoning_effort = None;
    opts.tool_refs.clear();
    upstream_state.script(
        "early",
        true,
        vec![
            Reply::Complete("alpha response", 20),
            Reply::Complete("beta response", 70),
            Reply::Complete("gamma response", 100),
            Reply::Complete("delta response", 40),
        ],
    );
    upstream_state.script(
        "early",
        false,
        vec![Reply::Complete(
            "preface <summary>measured summary</summary> postface",
            75,
        )],
    );
    let cancel = CancellationToken::new();
    let mut agent = factory
        .open(session(&fixture, log.clone(), opts.clone()), &cancel)
        .await
        .unwrap();
    for id in ["alpha", "beta", "gamma"] {
        let result = settled(agent.run_turn(fixture.input(id), cancel.clone()).await);
        assert_eq!(result["subtype"], "success", "{result:?}");
        if id != "gamma" {
            owner.done(&fixture, &result).await;
        }
    }
    let pending = log.pending().await;
    let before = fixture.log.all().await;
    assert_eq!(pending["start_uuid"], before[0]["uuid"]);
    let end = before
        .iter()
        .find(|row| {
            row.get("content")
                .is_some_and(|text| text == "message beta")
        })
        .unwrap();
    assert_eq!(pending["end_uuid"], end["uuid"]);
    assert_eq!(
        pending["compact_content"],
        "[Compact] measured summary\n\n<last-user-message>\nmessage beta\n</last-user-message>"
    );
    tokio::fs::write(
        root.join("real-pending.json"),
        serde_json::to_vec_pretty(&pending).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(log.reads.load(Ordering::SeqCst), 1);
    agent.close().await.unwrap();
    let mut agent = factory
        .open(session(&fixture, log.clone(), opts.clone()), &cancel)
        .await
        .unwrap();
    assert_eq!(
        owner.stats.lock().unwrap().last().unwrap().total_tokens,
        100
    );
    let gate = Arc::new(Gate::default());
    let refresh_gate = Arc::new(Gate::default());
    *log.write_gate.lock().unwrap() = Some(gate.clone());
    *owner.refresh_gate.lock().unwrap() = Some(refresh_gate.clone());
    owner.pending.lock().unwrap().push("delta".into());
    let input = fixture.input("delta");
    let input_token = cancel.clone();
    let turn = tokio::spawn(async move {
        let result = settled(agent.run_turn(input, input_token).await);
        (agent, result)
    });
    gate.wait().await;
    owner
        .pending
        .lock()
        .unwrap()
        .push("next-while-writing".into());
    assert!(owner.cuts.lock().unwrap().is_empty());
    assert_eq!(upstream_state.requests_for("early").len(), 4);
    gate.allow();
    refresh_gate.wait().await;
    assert_eq!(upstream_state.requests_for("early").len(), 4);
    {
        let cuts = owner.cuts.lock().unwrap();
        assert_eq!(cuts[0].1, ["next-while-writing"]);
        assert_eq!(cuts[0].0.committed_input_ids, ["delta"]);
        assert!(cuts[0].0.stats.total_tokens < 100);
    }
    assert!(
        !fixture
            .bus
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.request_id == "delta" && event.kind == "turn_started")
    );
    refresh_gate.allow();
    let (mut agent, result) = turn.await.unwrap();
    assert_eq!(result["result"], "delta response");
    assert!(
        !fixture
            .bus
            .kinds()
            .contains(&"session_history_refreshed".into())
    );
    let requests = upstream_state.requests_for("early");
    let summary = requests
        .iter()
        .find(|request| request["stream"] == false)
        .unwrap();
    assert_eq!(summary["prompt_cache_key"], SID);
    let prefix = summary["messages"].as_array().unwrap();
    assert_eq!(prefix[0]["content"], "frozen system\n\nappend");
    assert_eq!(prefix[3]["content"], "message beta");
    assert!(
        prefix[4]["content"]
            .to_string()
            .contains("DO NOT call any tools")
    );
    assert!(
        requests.last().unwrap()["messages"][1]["content"]
            .as_str()
            .unwrap()
            .starts_with("[Compact]")
    );
    let rows = fixture.log.all().await;
    assert_eq!(&rows[..before.len()], before);
    let compact = rows
        .iter()
        .find(|row| {
            row.get("sender")
                .is_some_and(|sender| sender == "compaction")
        })
        .unwrap();
    let delta = rows
        .iter()
        .find(|row| {
            row.get("content")
                .is_some_and(|text| text == "message delta")
        })
        .unwrap();
    assert_eq!(compact["usage_boundary_uuid"], delta["uuid"]);
    assert!(!compact.contains_key("parent_uuid"));
    assert!(log.read_aux(AUX, &cancel).await.unwrap().is_none());
    assert_eq!(log.reads.load(Ordering::SeqCst), 2);
    owner.done(&fixture, &result).await;
    opts.model = config.model("anthropic").unwrap();
    agent.configure(opts.clone(), &cancel).await.unwrap();
    upstream_state.script(
        "anthropic",
        false,
        vec![Reply::Complete("<summary>anthropic summary</summary>", 0)],
    );
    let receipt = agent
        .compact(
            context("manual"),
            Some("   retain build result  ".into()),
            cancel.clone(),
        )
        .await
        .unwrap();
    assert_eq!(receipt["original_tokens"], 0);
    assert_eq!(receipt["compressed_tokens"], 0);
    let anthropic = upstream_state.requests_for("anthropic");
    let tail = anthropic[0]["messages"].as_array().unwrap().last().unwrap();
    assert!(tail.to_string().contains("retain build result"));
    assert!(
        tail.to_string()
            .contains("highest priority for summary content")
    );
    assert!(fixture.bus.kinds().contains(&"context_stats".into()));
    let report = ledger.report(SID, 30, &cancel).await.unwrap();
    let calls = report["calls"].as_array().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|row| row["purpose"] == "compact")
            .count(),
        2
    );
    let head: String =
        db.0.lock()
            .unwrap()
            .query_row(
                "SELECT fp FROM cache_head WHERE session_id=?",
                [SID],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(calls[0]["fp"], head);
    tokio::fs::write(
        root.join("real-cache.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .await
    .unwrap();

    opts.model = config.model("overflow").unwrap();
    agent.configure(opts.clone(), &cancel).await.unwrap();
    upstream_state.script(
        "overflow",
        true,
        vec![
            Reply::Complete("before overflow", 25),
            Reply::Overflow,
            Reply::Complete("recovered", 25),
        ],
    );
    upstream_state.script(
        "overflow",
        false,
        vec![
            Reply::Overflow,
            Reply::Complete("<summary>small cut</summary>", 23),
        ],
    );
    let seed_result = settled(
        agent
            .run_turn(fixture.input("seed-overflow"), cancel.clone())
            .await,
    );
    assert_eq!(seed_result["result"], "before overflow");
    owner.done(&fixture, &seed_result).await;
    let recovered = settled(
        agent
            .run_turn(fixture.input("overflow"), cancel.clone())
            .await,
    );
    assert_eq!(recovered["result"], "recovered", "{recovered:?}");
    assert_eq!(recovered["num_turns"], 1);
    assert_eq!(upstream_state.requests_for("overflow").len(), 5);
    owner.done(&fixture, &recovered).await;

    opts.model = config.model("bad").unwrap();
    agent.configure(opts, &cancel).await.unwrap();
    let transport_gate = Arc::new(Gate::default());
    upstream_state.script(
        "bad",
        false,
        vec![
            Reply::Fail,
            Reply::Gate(transport_gate.clone(), "<summary>late</summary>"),
        ],
    );
    let frozen = fixture.log.all().await;
    assert!(
        matches!(agent.compact(context("provider-failure"), None, cancel.clone()).await, Err(error) if error.kind == ErrorKind::Internal && error.detail.contains("compact failed"))
    );
    let interrupted = CancellationToken::new();
    let request_cancel = interrupted.clone();
    let completion = tokio::spawn(async move {
        let outcome = agent
            .compact(context("cancelled"), None, request_cancel)
            .await;
        agent.close().await.unwrap();
        outcome
    });
    transport_gate.wait().await;
    interrupted.cancel();
    let outcome = tokio::time::timeout(TIMEOUT, completion)
        .await
        .unwrap()
        .unwrap();
    transport_gate.allow();
    assert!(matches!(outcome, Err(error) if error.kind == ErrorKind::Conflict));
    assert_eq!(fixture.log.all().await, frozen);
    assert_eq!(log.reads.load(Ordering::SeqCst), 2);
    for (model, draft, bridge) in [
        ("sse-clear", false, false),
        ("sse-draft", true, true),
        ("sse-draft-no-owner", true, false),
    ] {
        sse_overflow(
            &upstream_state,
            boot.source.clone(),
            provider.port.clone(),
            model,
            draft,
            bridge,
        )
        .await;
    }
    assert!(
        upstream_state
            .scripts
            .lock()
            .unwrap()
            .values()
            .all(VecDeque::is_empty)
    );
    tokio::fs::copy(&fixture.log.path, root.join("real-compaction.jsonl"))
        .await
        .unwrap();
    let requests = upstream_state
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|(_, request)| request.clone())
        .collect::<Vec<_>>();
    tokio::fs::write(
        root.join("real-requests.json"),
        serde_json::to_vec_pretty(&requests).unwrap(),
    )
    .await
    .unwrap();
    let events = fixture
        .bus
        .events
        .lock()
        .unwrap()
        .iter()
        .map(event_payload)
        .collect::<Vec<_>>();
    tokio::fs::write(
        root.join("real-events.json"),
        serde_json::to_vec_pretty(&events).unwrap(),
    )
    .await
    .unwrap();
    provider.shutdown.shutdown().await.unwrap();
    stop.cancel();
    server.await.unwrap().unwrap();
}

fn aux_for(rows: &[Document], summary: &str) -> Document {
    object(json!({
        "compact_content": summary, "start_uuid": rows[0]["uuid"], "end_uuid": rows[0]["uuid"],
        "timestamp": "2026-03-05T04:03:02", "usage": {"prompt_tokens": 80, "completion_tokens": 10}
    }))
}

fn tiny_window() -> AgentSettings {
    let mut config = settings();
    config.model.context_window_tokens = 100;
    config.model.keep_recent_tokens = 30;
    config
}

#[tokio::test]
async fn failed_manual_compact_replaces_undeletable_candidate_and_recovers_without_it() {
    let f = Fixture::new(vec![text("bad compact response"), text("after failure")]);
    let rows = seed(
        &f.log,
        vec![
            storage_user("alpha", None),
            storage_assistant("beta", vec![], 100),
        ],
    )
    .await;
    let cancel = CancellationToken::new();
    f.log
        .write_aux(AUX, aux_for(&rows, "[Compact] discarded"), &cancel)
        .await
        .unwrap();
    let owner = Arc::new(RefreshOwner::new(&f));
    let log = Arc::new(ObservedDisk::new(f.log.clone()));
    log.fail_unlink.store(true, Ordering::SeqCst);
    let factory = disk_config(&f, owner);
    let mut opts = tiny_window();
    let mut agent = factory
        .open(session(&f, log.clone(), opts.clone()), &cancel)
        .await
        .unwrap();
    let failure = agent
        .compact(context("bad-compact"), None, cancel.clone())
        .await
        .unwrap_err();
    assert_eq!(failure.kind, ErrorKind::InvalidInput);
    assert_eq!(failure.detail, "can't extract summary");
    let discarded = log.read_aux(AUX, &cancel).await.unwrap().unwrap();
    assert_eq!(discarded.len(), 1);
    assert!(Uuid::parse_str(discarded["discarded"].as_str().unwrap()).is_ok());
    assert_eq!(f.log.all().await, rows);
    agent.close().await.unwrap();
    opts.model.context_window_tokens = 1000;
    let mut reopened = factory
        .open(session(&f, log.clone(), opts), &cancel)
        .await
        .unwrap();
    assert_eq!(
        settled(
            reopened
                .run_turn(f.input("continuing"), cancel.clone())
                .await
        )["result"],
        "after failure"
    );
    assert!(f.log.all().await.iter().all(|row| {
        row.get("sender")
            .is_none_or(|sender| sender != "compaction")
    }));
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn compact_input_rollback_preserves_candidate_and_uncertain_commit_fences_until_reopen() {
    let f = Fixture::new(vec![text("first after compaction")]);
    let rows = seed(
        &f.log,
        vec![
            storage_user("alpha", Some("user")),
            storage_assistant("beta", vec![], 100),
        ],
    )
    .await;
    let cancel = CancellationToken::new();
    let pending = aux_for(&rows, "[Compact] selected");
    f.log
        .write_aux(AUX, pending.clone(), &cancel)
        .await
        .unwrap();
    let owner = Arc::new(RefreshOwner::new(&f));
    let log = Arc::new(ObservedDisk::new(f.log.clone()));
    let factory = disk_config(&f, owner.clone());
    let mut agent = factory
        .open(session(&f, log.clone(), tiny_window()), &cancel)
        .await
        .unwrap();
    *f.log.fault.lock().unwrap() = Some(("failed-input", Fault::Rollback));
    let error = settled(
        agent
            .run_turn(f.input("failed-input"), cancel.clone())
            .await,
    );
    assert_eq!(error["subtype"], "error_during_execution");
    assert_eq!(
        log.read_aux(AUX, &cancel).await.unwrap(),
        Some(pending.clone())
    );
    assert!(owner.cuts.lock().unwrap().is_empty());
    assert!(f.provider.requests.lock().unwrap().is_empty());
    owner.done(&f, &error).await;
    *f.log.fault.lock().unwrap() = Some(("uncertain-input", Fault::Uncertain));
    assert!(
        matches!(agent.run_turn(f.input("uncertain-input"), cancel.clone()).await, Err(error) if error.kind == ErrorKind::WriteUncertain)
    );
    assert!(agent.control().request_snapshot().is_err());
    assert_eq!(log.read_aux(AUX, &cancel).await.unwrap(), Some(pending));
    assert!(owner.cuts.lock().unwrap().is_empty());
    assert!(f.provider.requests.lock().unwrap().is_empty());
    agent.close().await.unwrap();
    let mut reopened = factory
        .open(session(&f, log.clone(), tiny_window()), &cancel)
        .await
        .unwrap();
    assert!(log.read_aux(AUX, &cancel).await.unwrap().is_none());
    let prefix = reopened.control().request_snapshot().unwrap().prefix;
    assert!(
        matches!(&prefix.messages[1].content, ModelContent::User {text, ..} if text == "[Compact] selected")
    );
    assert_eq!(
        settled(reopened.run_turn(f.input("recovered"), cancel).await)["result"],
        "first after compaction"
    );
    assert_eq!(
        f.log
            .all()
            .await
            .iter()
            .filter(|row| row
                .get("sender")
                .is_some_and(|sender| sender == "compaction"))
            .count(),
        1
    );
}

#[tokio::test]
async fn compact_tail_preserves_tool_pairs_and_usage_boundary_and_rewind_remains_readable() {
    let f = Fixture::new(vec![text("post-pair")]);
    let cancel = CancellationToken::new();
    let tool = tool("pair", "write");
    let mut assistant = storage_assistant("retained", vec![tool], 100);
    assistant.insert("usage_boundary_uuid".into(), assistant["uuid"].clone());
    let retained = message_record(
        "tool",
        object(json!({
            "tool_call_id": "pair", "tool_success": true, "content": "tool content", "workspace": "/workspace",
            "media":[{"id":"tool-image","mime":"image/png","bytes":12,"width":20,"height":30}]
        })),
    );
    let rows = seed(
        &f.log,
        vec![
            storage_user("root", Some("user")),
            assistant,
            retained,
            storage_assistant("new measurement", vec![], 100),
        ],
    )
    .await;
    f.log
        .write_aux(AUX, aux_for(&rows, "[Compact] prefix"), &cancel)
        .await
        .unwrap();
    let owner = Arc::new(RefreshOwner::new(&f));
    let log = Arc::new(ObservedDisk::new(f.log.clone()));
    let factory = disk_config(&f, owner.clone());
    let mut agent = factory
        .open(session(&f, log, tiny_window()), &cancel)
        .await
        .unwrap();
    let reply = settled(agent.run_turn(f.input("with-tail"), cancel.clone()).await);
    assert_eq!(reply["result"], "post-pair");
    let physical = f.log.all().await;
    assert_eq!(&physical[..rows.len()], rows);
    let compact = &physical[rows.len()];
    let assistant = &physical[rows.len() + 1];
    assert_eq!(assistant["usage_boundary_uuid"], assistant["uuid"]);
    assert_eq!(assistant["usage"], rows[1]["usage"]);
    assert_eq!(assistant["stop_reason"], "stop");
    let new_tool = &physical[rows.len() + 2];
    assert_eq!(new_tool["parent_uuid"], assistant["uuid"]);
    for field in [
        "media",
        "tool_call_id",
        "tool_success",
        "workspace",
        "content",
        "ts",
    ] {
        assert_eq!(new_tool[field], rows[2][field]);
    }
    assert_ne!(new_tool["uuid"], rows[2]["uuid"]);
    assert_eq!(compact["unzip_last_uuid"], rows[0]["uuid"]);
    let captured = f.provider.requests.lock().unwrap();
    assert!(
        matches!(&captured[0].snapshot.messages[3].content, ModelContent::Tool { tool_call_id, .. } if tool_call_id == "pair")
    );
    assert_eq!(owner.cuts.lock().unwrap()[0].0.stats.message_count, 5);
    assert!(owner.cuts.lock().unwrap()[0].0.stats.total_tokens < 100);
}

#[tokio::test]
async fn owner_snapshot_failure_is_lagged_after_durable_compaction_and_never_replays_input() {
    let f = Fixture::new(vec![text("fresh")]);
    let cancel = CancellationToken::new();
    let rows = seed(
        &f.log,
        vec![
            storage_user("alpha", Some("user")),
            storage_assistant("beta", vec![], 100),
        ],
    )
    .await;
    f.log
        .write_aux(AUX, aux_for(&rows, "[Compact] kept"), &cancel)
        .await
        .unwrap();
    let owner = Arc::new(RefreshOwner::new(&f));
    owner.fail_refresh.store(true, Ordering::SeqCst);
    let factory = disk_config(&f, owner.clone());
    let mut agent = factory
        .open(session(&f, f.log.clone(), tiny_window()), &cancel)
        .await
        .unwrap();
    assert!(
        matches!(agent.run_turn(f.input("confirmed"), cancel.clone()).await, Err(error) if error.kind == ErrorKind::Lagged)
    );
    assert!(f.provider.requests.lock().unwrap().is_empty());
    assert_eq!(
        owner.cuts.lock().unwrap()[0].0.cause,
        RefreshCause::Compaction
    );
    let existing = f.log.all().await;
    let mut failure = event_record(&identified(event(
        &context("confirmed"),
        "turn_result",
        object(json!({"subtype":"error_during_execution","is_error":true})),
    )));
    failure.insert(
        "parent_uuid".into(),
        existing.last().unwrap()["uuid"].clone(),
    );
    let mut done = event_record(&identified(event(
        &context("confirmed"),
        "done",
        Document::new(),
    )));
    done.insert("parent_uuid".into(), failure["uuid"].clone());
    let suffix = vec![failure, done];
    f.log.append(suffix.clone(), &cancel).await.unwrap();
    *owner.terminal.lock().unwrap() = suffix;
    let result = settled(agent.run_turn(f.input("fresh"), cancel).await);
    assert_eq!(result["result"], "fresh");
    assert_eq!(
        f.log
            .all()
            .await
            .iter()
            .filter(|row| row["role"] == "user"
                && row
                    .get("content")
                    .is_some_and(|text| text == "message confirmed"))
            .count(),
        1
    );
}

#[tokio::test]
async fn compact_rejects_changed_tail_during_generation() {
    let f = Fixture::new(vec![text("<summary>unused</summary>")]);
    let cancel = CancellationToken::new();
    let rows = seed(&f.log, vec![storage_user("alpha", Some("user"))]).await;
    let mut agent = f.open(settings()).await;
    let replacement = storage_user("other owner input", Some("system"));
    f.log
        .append(vec![replacement.clone()], &cancel)
        .await
        .unwrap();
    let error = agent
        .compact(context("stale-compact"), None, cancel)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conflict);
    assert!(
        error
            .detail
            .contains("session chain changed during compaction")
    );
    assert_eq!(f.log.all().await, [rows[0].clone(), replacement]);
}

#[tokio::test]
async fn archived_branches_exceeding_the_old_physical_limit_reopen_and_append() {
    let f = Fixture::new(vec![text("long history survived"), text("continues")]);
    let log_path = f.log.path.clone();
    let old_tip = tokio::task::spawn_blocking(move || {
        let mut writer = std::io::BufWriter::new(std::fs::File::create(&log_path).unwrap());
        let size = 2 * 1024 * 1024;
        let payload = "l".repeat(size);
        let mut row = storage_user(&payload, Some("user"));
        let mut parent = None;
        for number in 0..65 {
            let id = format!("archived-{number}");
            row["uuid"] = json!(id);
            if let Some(parent) = &parent {
                row.insert("parent_uuid".into(), json!(parent));
            }
            serde_json::to_writer(&mut writer, &row).unwrap();
            writer.write_all(b"\n").unwrap();
            parent = Some(id);
        }
        let mut compact = storage_user("[Compact] long history", Some("compaction"));
        compact.insert("unzip_last_uuid".into(), json!(parent));
        compact.insert("usage_boundary_uuid".into(), compact["uuid"].clone());
        serde_json::to_writer(&mut writer, &compact).unwrap();
        writer.write_all(b"\n").unwrap();
        writer.flush().unwrap();
        writer.get_ref().sync_all().unwrap();
        assert!(writer.get_ref().metadata().unwrap().len() > 128 * 1024 * 1024);
        compact["uuid"].as_str().unwrap().to_owned()
    })
    .await
    .unwrap();
    let cancel = CancellationToken::new();
    let owner = Arc::new(RefreshOwner::new(&f));
    let log = Arc::new(ObservedDisk::new(f.log.clone()));
    let factory = disk_config(&f, owner);
    let mut agent = factory
        .open(session(&f, log.clone(), settings()), &cancel)
        .await
        .unwrap();
    assert_eq!(
        agent.control().request_snapshot().unwrap().prefix.messages[1]
            .uuid
            .as_deref(),
        Some(old_tip.as_str())
    );
    assert_eq!(
        settled(
            agent
                .run_turn(f.input("append after compaction"), cancel.clone())
                .await
        )["result"],
        "long history survived"
    );
    assert_eq!(
        settled(agent.run_turn(f.input("second append"), cancel).await)["result"],
        "continues"
    );
    assert_eq!(log.reads.load(Ordering::SeqCst), 2);
    assert_eq!(
        agent
            .control()
            .request_snapshot()
            .unwrap()
            .prefix
            .messages
            .len(),
        6
    );
}

#[tokio::test]
async fn corrupt_consumed_and_split_tool_candidates_are_not_applied() {
    for invalid in ["invalid-json", "unmatched", "split-tool"] {
        let f = Fixture::new(vec![text("kept original")]);
        let cancel = CancellationToken::new();
        let mut result = message_record(
            "tool",
            object(json!({ "tool_call_id": "call", "content": "retained result" })),
        );
        result.insert("tool_success".into(), json!(true));
        let rows = seed(
            &f.log,
            vec![
                storage_user("original", None),
                storage_assistant("pair", vec![tool("call", "write")], 100),
                result,
            ],
        )
        .await;
        if invalid == "invalid-json" {
            tokio::fs::write(
                f.log.path.with_file_name("pending_compact.json"),
                b"corrupt",
            )
            .await
            .unwrap();
        } else {
            let mut aux = aux_for(&rows, "[Compact] invalid");
            aux["end_uuid"] = if invalid == "unmatched" {
                json!("missing")
            } else {
                rows[1]["uuid"].clone()
            };
            f.log.write_aux(AUX, aux, &cancel).await.unwrap();
        }
        let mut opts = tiny_window();
        opts.model.context_window_tokens = 1000;
        let mut agent = f.open(opts).await;
        assert!(f.log.read_aux(AUX, &cancel).await.unwrap().is_none());
        assert_eq!(
            settled(agent.run_turn(f.input("next"), cancel).await)["result"],
            "kept original"
        );
    }
}

#[tokio::test]
async fn empty_manual_compact_ignores_tools_and_preserves_the_declared_prefix() {
    let f = Fixture::new(vec![vec![completed(
        vec![
            ContentBlock::Text("<summary></summary>".into()),
            tool("ignored", "write"),
        ],
        "tool_calls",
        true,
    )]]);
    let cancel = CancellationToken::new();
    let mut agent = f.open(settings()).await;
    let receipt = agent
        .compact(context("empty"), Some(" \t ".into()), cancel.clone())
        .await
        .unwrap();
    assert_eq!(receipt["original_tokens"], 20);
    assert_eq!(receipt["compressed_tokens"], 3);
    assert_eq!(f.tools.invocations.load(Ordering::SeqCst), 0);
    let records = f.log.all().await;
    assert_eq!(records.len(), 1);
    assert!(!records[0].contains_key("unzip_last_uuid"));
    assert_eq!(records[0]["usage_boundary_uuid"], records[0]["uuid"]);
    assert_eq!(records[0]["content"], "[Compact] ");
    {
        let requests = f.provider.requests.lock().unwrap();
        assert!(!requests[0].stream);
        assert_eq!(requests[0].snapshot.messages.len(), 1);
        assert_eq!(requests[0].snapshot.tools.len(), 1);
        assert_eq!(requests[0].session_id.as_deref(), Some(SID));
        assert!(
            matches!(requests[0].tail.as_ref().map(|m| &m.content), Some(ModelContent::User { text, .. }) if !text.contains("Additional instruction"))
        );
    }
    assert!(f.bus.events.lock().unwrap().iter().any(|event| {
        event.kind == "notice"
            && event.fields["message"]
                .as_str()
                .unwrap()
                .contains("resubscribe")
    }));
    assert!(!f.bus.kinds().contains(&"compact_done".into()));
}

#[tokio::test]
async fn manual_rollback_and_uncertain_append_have_distinct_reopen_results() {
    for fault in [Fault::Rollback, Fault::Uncertain] {
        let f = Fixture::new(vec![text("<summary>rewrite</summary>")]);
        let rows = seed(&f.log, vec![storage_user("before", None)]).await;
        let mut agent = f.open(settings()).await;
        *f.log.fault.lock().unwrap() = Some(("user", fault));
        let error = agent
            .compact(context("fault"), None, CancellationToken::new())
            .await
            .unwrap_err();
        let expected = if fault == Fault::Rollback {
            ErrorKind::Internal
        } else {
            ErrorKind::WriteUncertain
        };
        assert_eq!(error.kind, expected);
        assert!(!f.bus.kinds().contains(&"context_stats".into()));
        if fault == Fault::Rollback {
            assert_eq!(f.log.all().await, rows);
        } else {
            assert!(agent.control().request_snapshot().is_err());
        }
        agent.close().await.unwrap();
        let reopened = f.open(settings()).await;
        let expected = if fault == Fault::Rollback {
            "before"
        } else {
            "[Compact] rewrite\n\n<last-user-message>\nbefore\n</last-user-message>"
        };
        assert!(
            matches!(&reopened.control().request_snapshot().unwrap().prefix.messages[1].content, ModelContent::User { text, .. } if text == expected)
        );
    }
}

fn factory_for(f: &Fixture) -> Factory {
    let ports = Arc::new(OptionalPorts {
        path: f.temp.path().join("spill"),
        fail_spill: false,
    });
    Factory {
        deps: Arc::new(AgentDependencies {
            config: Arc::new(Config(object(json!({"steer": true, "retries": 1})))),
            provider: f.provider.clone(),
            tools: f.tools.clone(),
            cache: ports.clone(),
            spills: ports,
        }),
        workers: Arc::new(Semaphore::new(2)),
    }
}

#[tokio::test]
async fn failed_auto_generation_is_visible_and_next_attempt_uses_local_measurement() {
    let f = Fixture::new(vec![vec![], text("<summary>retried</summary>")]);
    let cancel = CancellationToken::new();
    let rows = seed(
        &f.log,
        vec![
            storage_user(&"中文".repeat(70), None),
            storage_assistant("without usage", vec![], 0),
            storage_user("recent", None),
        ],
    )
    .await;
    let owner = Arc::new(RefreshOwner::new(&f));
    let log = Arc::new(ObservedDisk::new(f.log.clone()));
    let mut agent = factory_for(&f)
        .open_runtime(
            session(&f, log.clone(), tiny_window()),
            Some(owner.clone()),
            &cancel,
        )
        .await
        .unwrap();
    agent
        .prepare_window(&context("start"), false, &cancel)
        .await
        .unwrap();
    f.bus.wait_for("notice").await;
    assert!(
        agent
            .pending_cut(&context("finished"), 0, true, &cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert!(log.read_aux(AUX, &cancel).await.unwrap().is_none());
    assert_eq!(f.log.all().await, rows);
    agent
        .prepare_window(&context("retry"), false, &cancel)
        .await
        .unwrap();
    let cut = agent
        .pending_cut(&context("collect"), 0, true, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cut, 2);
    let data = log.read_aux(AUX, &cancel).await.unwrap().unwrap();
    assert_eq!(data["end_uuid"], rows[1]["uuid"]);
    assert_eq!(
        f.bus
            .kinds()
            .iter()
            .filter(|kind| *kind == "notice")
            .count(),
        1
    );
    assert!(
        owner
            .signals
            .lock()
            .unwrap()
            .contains(&("auto", "no_response"))
    );
    Box::new(agent).close().await.unwrap();
}

struct CalledProvider {
    inner: Arc<FakeProvider>,
    called: Notify,
}

#[async_trait]
impl ModelProvider for CalledProvider {
    async fn generate(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelCall> {
        let call = self.inner.generate(request, cancel).await;
        self.called.notify_one();
        call
    }
}

#[tokio::test]
async fn cancelled_inflight_candidate_and_unconfirmed_aux_cannot_survive_restart() {
    let mut held = Step::frame(ModelFrame::AttemptStarted(1));
    held.hold = true;
    let f = Fixture::new(vec![vec![held], text("<summary>unconfirmed</summary>")]);
    let cancel = CancellationToken::new();
    seed(
        &f.log,
        vec![
            storage_user("alpha", None),
            storage_assistant("beta", vec![], 100),
        ],
    )
    .await;
    let owner = Arc::new(RefreshOwner::new(&f));
    let log = Arc::new(ObservedDisk::new(f.log.clone()));
    let mut factory = factory_for(&f);
    let provider = Arc::new(CalledProvider {
        inner: f.provider.clone(),
        called: Notify::new(),
    });
    Arc::get_mut(&mut factory.deps).unwrap().provider = provider.clone();
    let mut agent = factory
        .open_runtime(
            session(&f, log.clone(), tiny_window()),
            Some(owner),
            &cancel,
        )
        .await
        .unwrap();
    agent
        .prepare_window(&context("start"), false, &cancel)
        .await
        .unwrap();
    tokio::time::timeout(TIMEOUT, provider.called.notified())
        .await
        .unwrap();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let error = agent
        .pending_cut(&context("collect"), 0, true, &cancelled)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert!(log.read_aux(AUX, &cancel).await.unwrap().is_none());
    log.fail_write_aux.store(true, Ordering::SeqCst);
    agent
        .prepare_window(&context("retry"), false, &cancel)
        .await
        .unwrap();
    f.bus.wait_for("notice").await;
    assert!(
        agent
            .pending_cut(&context("collect"), 0, true, &cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert!(log.read_aux(AUX, &cancel).await.unwrap().is_none());
    Box::new(agent).close().await.unwrap();
    let reopened = f.open(settings()).await;
    assert!(
        matches!(&reopened.control().request_snapshot().unwrap().prefix.messages[1].content, ModelContent::User { text, .. } if text == "alpha")
    );
}

#[tokio::test]
async fn warm_rewind_rebuilds_even_without_a_preceding_agent_turn() {
    let f = Fixture::new(vec![text("after rewind")]);
    let cancel = CancellationToken::new();
    let old = seed(
        &f.log,
        vec![
            storage_user("keep", None),
            storage_assistant("original assistant", vec![], 100),
            storage_user("discard live suffix", None),
        ],
    )
    .await;
    let owner = Arc::new(RefreshOwner::new(&f));
    let log = Arc::new(ObservedDisk::new(f.log.clone()));
    let factory = disk_config(&f, owner.clone());
    let mut agent = factory
        .open(session(&f, log.clone(), settings()), &cancel)
        .await
        .unwrap();
    let mut rewound = storage_assistant("rewound assistant", vec![], 100);
    rewound.insert("usage_boundary_uuid".into(), rewound["uuid"].clone());
    rewound.insert("parent_uuid".into(), old[0]["uuid"].clone());
    f.log.append(vec![rewound.clone()], &cancel).await.unwrap();
    owner.reopen.store(true, Ordering::SeqCst);
    let result = settled(agent.run_turn(f.input("continue"), cancel).await);
    assert_eq!(result["result"], "after rewind");
    let disk = f.log.all().await;
    assert_eq!(disk[4]["parent_uuid"], rewound["uuid"]);
    let requests = f.provider.requests.lock().unwrap();
    assert!(
        matches!(&requests[0].snapshot.messages[2].content, ModelContent::Assistant(blocks) if matches!(&blocks[0], ContentBlock::Text(text) if text == "rewound assistant"))
    );
    assert_eq!(log.reads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn manual_compaction_acknowledges_disk_success_despite_failed_refresh() {
    for with_owner in [true, false] {
        let f = Fixture::new(vec![text("<summary>committed</summary>")]);
        let cancel = CancellationToken::new();
        let rows = seed(&f.log, vec![storage_user("before", None)]).await;
        let owner = Arc::new(RefreshOwner::new(&f));
        owner.fail_refresh.store(true, Ordering::SeqCst);
        let factory = if with_owner {
            disk_config(&f, owner.clone())
        } else {
            *f.bus.reject.lock().unwrap() = Some("notice");
            f.factory.clone()
        };
        let mut agent = factory
            .open(session(&f, f.log.clone(), settings()), &cancel)
            .await
            .unwrap();
        let receipt = agent
            .compact(context("durable"), None, cancel)
            .await
            .unwrap();
        assert_eq!(receipt["original_tokens"], 20);
        assert_eq!(receipt["compressed_tokens"], 3);
        let durable = f.log.all().await;
        assert_eq!(&durable[..1], &rows);
        assert_eq!(durable.len(), 2);
        assert_eq!(durable[1]["sender"], "compaction");
        assert_eq!(f.provider.requests.lock().unwrap().len(), 1);
        assert_eq!(owner.cuts.lock().unwrap().len(), usize::from(with_owner));
    }
}

#[tokio::test]
async fn open_ignores_compact_batches_torn_at_root_inside_tool_pair_or_after_input() {
    for prefix_len in [1, 2, 5] {
        let f = Fixture::new(vec![text("from confirmed chain")]);
        let cancel = CancellationToken::new();
        let retained = message_record(
            "tool",
            object(
                json!({"tool_call_id":"pair", "content":"confirmed result", "tool_success":true}),
            ),
        );
        let rows = seed(
            &f.log,
            vec![
                storage_user("before", None),
                storage_assistant("tool call", vec![tool("pair", "write")], 100),
                retained,
                storage_assistant("end", vec![], 100),
            ],
        )
        .await;
        let data = aux_for(&rows, "[Compact] torn");
        f.log.write_aux(AUX, data.clone(), &cancel).await.unwrap();
        let log = Arc::new(ObservedDisk::new(f.log.clone()));
        log.torn_rows.store(prefix_len, Ordering::SeqCst);
        let owner = Arc::new(RefreshOwner::new(&f));
        let factory = disk_config(&f, owner.clone());
        let mut agent = factory
            .open(session(&f, log.clone(), tiny_window()), &cancel)
            .await
            .unwrap();
        let mut input = f.input("torn");
        input.messages.push(message("other-prepared"));
        assert!(
            matches!(agent.run_turn(input, cancel.clone()).await, Err(error) if error.kind == ErrorKind::WriteUncertain)
        );
        assert_eq!(f.log.all().await.len(), rows.len() + prefix_len);
        assert!(owner.cuts.lock().unwrap().is_empty());
        agent.close().await.unwrap();
        let mut reopened = factory
            .open(session(&f, log.clone(), settings()), &cancel)
            .await
            .unwrap();
        assert_eq!(
            *owner.recovered_tip.lock().unwrap(),
            rows.last().unwrap()["uuid"].as_str().map(str::to_owned)
        );
        assert_eq!(log.read_aux(AUX, &cancel).await.unwrap(), Some(data));
        let request = reopened.control().request_snapshot().unwrap();
        assert_eq!(request.prefix.messages.len(), rows.len() + 1);
        assert!(
            matches!(&request.prefix.messages[3].content, ModelContent::Tool { tool_call_id, .. } if tool_call_id == "pair")
        );
        let result = settled(reopened.run_turn(f.input("next"), cancel).await);
        assert_eq!(result["result"], "from confirmed chain");
        assert_eq!(
            f.log.all().await[rows.len() + prefix_len]["parent_uuid"],
            rows.last().unwrap()["uuid"]
        );
    }
}

#[tokio::test]
async fn compact_steer_ack_loss_keeps_other_pending_input_out_of_refresh() {
    let f = Fixture::new(vec![vec![completed(
        vec![tool("steer", "write")],
        "tool_calls",
        true,
    )]]);
    let cancel = CancellationToken::new();
    let rows = seed(
        &f.log,
        vec![
            storage_user("old", None),
            storage_assistant("old reply", vec![], 10),
        ],
    )
    .await;
    f.log
        .write_aux(AUX, aux_for(&rows, "[Compact] old"), &cancel)
        .await
        .unwrap();
    let log = Arc::new(ObservedDisk::new(f.log.clone()));
    let owner = Arc::new(RefreshOwner::new(&f));
    let factory = disk_config(&f, owner.clone());
    let mut opts = settings();
    opts.model.context_window_tokens = 20;
    opts.model.keep_recent_tokens = 5;
    let mut agent = factory
        .open(session(&f, log.clone(), opts), &cancel)
        .await
        .unwrap();
    let gate = Arc::new(Gate::default());
    *log.write_gate.lock().unwrap() = Some(gate.clone());
    f.pending
        .lock()
        .unwrap()
        .messages
        .push(message("steer-lost"));
    f.pending.lock().unwrap().error = Some(false);
    owner.pending.lock().unwrap().push("steer-lost".into());
    let input = f.input("initial");
    let turn = tokio::spawn(async move { agent.run_turn(input, cancel).await });
    gate.wait().await;
    f.pending.lock().unwrap().messages.push(message("other"));
    owner.pending.lock().unwrap().push("other".into());
    gate.allow();
    assert!(matches!(turn.await.unwrap(), Err(error) if error.kind == ErrorKind::WriteUncertain));
    assert!(owner.cuts.lock().unwrap().is_empty());
    assert_eq!(
        owner.pending.lock().unwrap().as_slice(),
        ["steer-lost", "other"]
    );
    assert_eq!(
        f.pending.lock().unwrap().messages[0].context.request_id,
        "other"
    );
    assert!(
        f.bus
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.kind == "user_message_committed"
                && event.fields["origin_request_ids"] == json!(["steer-lost"]))
    );
}

#[tokio::test]
async fn zero_turns_does_not_consume_a_ready_compaction() {
    let f = Fixture::new(vec![]);
    let rows = seed(
        &f.log,
        vec![
            storage_user("before", None),
            storage_assistant("measured", vec![], 100),
        ],
    )
    .await;
    let cancel = CancellationToken::new();
    let pending = aux_for(&rows, "[Compact] left alone");
    f.log
        .write_aux(AUX, pending.clone(), &cancel)
        .await
        .unwrap();
    let mut opts = tiny_window();
    opts.max_turns = Some(0);
    let mut agent = f.open(opts).await;
    assert_eq!(
        settled(agent.run_turn(f.input("no-model"), cancel.clone()).await)["subtype"],
        "error_max_turns"
    );
    assert_eq!(f.log.read_aux(AUX, &cancel).await.unwrap(), Some(pending));
    assert_eq!(&f.log.all().await[..rows.len()], &rows);
    assert!(f.provider.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn aux_write_guard_blocks_revival_when_ack_unlink_and_marker_all_fail() {
    let f = Fixture::new(vec![text("<summary>lost acknowledgement</summary>")]);
    let cancel = CancellationToken::new();
    seed(
        &f.log,
        vec![
            storage_user("before", None),
            storage_assistant("measured", vec![], 100),
        ],
    )
    .await;
    let log = Arc::new(ObservedDisk::new(f.log.clone()));
    log.fail_write_aux.store(true, Ordering::SeqCst);
    log.fail_unlink.store(true, Ordering::SeqCst);
    log.fail_discard_marker.store(true, Ordering::SeqCst);
    let factory = factory_for(&f);
    let mut agent = factory
        .open_runtime(session(&f, log.clone(), tiny_window()), None, &cancel)
        .await
        .unwrap();
    agent
        .prepare_window(&context("armed"), false, &cancel)
        .await
        .unwrap();
    f.bus.wait_for("notice").await;
    assert!(
        agent
            .pending_cut(&context("collect"), 0, true, &cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        matches!(Box::new(agent).close().await, Err(error) if error.kind == ErrorKind::WriteUncertain)
    );
    assert!(log.read_aux(AUX, &cancel).await.unwrap().is_some());
    assert!(
        log.read_aux("pending_compact_write", &cancel)
            .await
            .unwrap()
            .is_some()
    );
    let mut reopened = factory
        .open_runtime(session(&f, log.clone(), tiny_window()), None, &cancel)
        .await
        .unwrap();
    assert!(
        reopened
            .pending_cut(&context("still fenced"), 0, false, &cancel)
            .await
            .unwrap()
            .is_none()
    );
    log.fail_unlink.store(false, Ordering::SeqCst);
    log.fail_discard_marker.store(false, Ordering::SeqCst);
    Box::new(reopened).close().await.unwrap();
    assert!(log.read_aux(AUX, &cancel).await.unwrap().is_none());
    assert!(
        log.read_aux("pending_compact_write", &cancel)
            .await
            .unwrap()
            .is_none()
    );
}

async fn sse_overflow(
    upstream: &Upstream,
    cfg: Arc<dyn ConfigSource>,
    provider: Arc<dyn ModelProvider>,
    model: &str,
    draft: bool,
    bridge: bool,
) {
    let f = Fixture::new(Vec::new());
    let cancel = CancellationToken::new();
    let owner = Arc::new(RefreshOwner::new(&f));
    let ports = Arc::new(OptionalPorts {
        path: f.temp.path().join("spill"),
        fail_spill: false,
    });
    let mut opts = settings();
    opts.model = cfg.snapshot().unwrap().model(model).unwrap();
    opts.tool_refs.clear();
    opts.thinking = None;
    let deps = AgentDependencies {
        config: cfg,
        provider,
        tools: f.tools.clone(),
        cache: crate::provider::cache_ledger(Db::open(Path::new(":memory:"))),
        spills: ports,
    };
    let factory = if bridge {
        new_with_history_owner(deps, owner.clone())
    } else {
        new(deps).unwrap()
    };
    seed(
        &f.log,
        vec![
            storage_user("older context", None),
            storage_assistant("measurement", vec![], 32),
        ],
    )
    .await;
    let mut streaming = vec![Reply::StreamOverflow { draft }];
    if !draft || bridge {
        upstream.script(
            model,
            false,
            vec![Reply::Complete("<summary>recovered SSE</summary>", 23)],
        );
        streaming.push(Reply::Complete("new complete answer", 24));
    }
    upstream.script(model, true, streaming);
    let mut agent = factory
        .open(session(&f, f.log.clone(), opts), &cancel)
        .await
        .unwrap();
    let result = settled(agent.run_turn(f.input("sse"), cancel).await);
    if draft && !bridge {
        assert_eq!(result["subtype"], "error_during_execution");
        assert!(
            result["errors"][0]
                .as_str()
                .unwrap()
                .contains("requires an ordered session refresh")
        );
        assert_eq!(upstream.requests_for(model).len(), 1);
    } else {
        assert_eq!(result["result"], "new complete answer", "{result:?}");
        assert_eq!(upstream.requests_for(model).len(), 3);
    }
    if bridge {
        let cuts = owner.cuts.lock().unwrap();
        assert!(matches!(
            cuts[0].0.cause,
            RefreshCause::ProviderRetry { attempt: Some(_) }
        ));
        assert_eq!(cuts[1].0.cause, RefreshCause::Compaction);
    }
    assert!(!f.bus.kinds().contains(&"session_history_refreshed".into()));
    assert!(!f.log.all().await.iter().any(|row| {
        row.get("content_blocks")
            .is_some_and(|blocks| blocks.to_string().contains("draft from old attempt"))
    }));
    agent.close().await.unwrap();
}
