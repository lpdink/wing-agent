use std::{collections::HashMap, sync::atomic::AtomicBool};

use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::StreamExt;
use tokio::sync::{Semaphore, mpsc};
use uuid::Uuid;

use super::*;
use crate::agent::compact::{
    CompactionSignal, ContextStats, HistoryOwner, RefreshCause, RefreshCut, TailUpdate,
};
use crate::{
    boundary::{
        provider::RetryPolicy,
        storage::{Database, SqliteJob},
    },
    provider::{CallIdentity, CallObservation, ProviderObserver},
};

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
    reminder_gate: Mutex<Option<Arc<Gate>>>,
    aux_written: Notify,
    fail_unlink: AtomicBool,
    fail_write_aux: AtomicBool,
    fail_discard_marker: AtomicBool,
    fail_guard_write: AtomicBool,
    torn_rows: AtomicUsize,
}

impl ObservedDisk {
    fn new(disk: Arc<Disk>) -> Self {
        Self {
            disk,
            reads: AtomicUsize::new(0),
            write_gate: Mutex::new(None),
            reminder_gate: Mutex::new(None),
            aux_written: Notify::new(),
            fail_unlink: AtomicBool::new(false),
            fail_write_aux: AtomicBool::new(false),
            fail_discard_marker: AtomicBool::new(false),
            fail_guard_write: AtomicBool::new(false),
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
            .into_document()
    }
}

#[async_trait]
impl HistoryLog for ObservedDisk {
    async fn records(
        &self,
        cancel: CancellationToken,
    ) -> Result<ResultStream<crate::boundary::storage::HistoryRecord>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.disk.records(cancel).await
    }

    async fn append_records(
        &self,
        records: Vec<crate::boundary::storage::HistoryRecord>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let reminder = if records[0]
            .get("sender")
            .is_some_and(|sender| sender == "system")
        {
            self.reminder_gate.lock().unwrap().take()
        } else {
            None
        };
        if let Some(gate) = reminder {
            gate.block().await;
        }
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
                    .append_records(records.into_iter().take(kept).collect(), cancel)
                    .await?;
                return Err(GatewayError::new(
                    ErrorKind::WriteUncertain,
                    "test disk retained a prefix of a compact batch",
                ));
            }
        }
        self.disk.append_records(records, cancel).await?;
        if let Some(gate) = gate {
            gate.block().await;
        }
        Ok(())
    }

    async fn read_aux(
        &self,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<crate::boundary::json::OwnedDocument>> {
        self.disk.read_aux(key, cancel).await
    }

    async fn write_aux_owned(
        &self,
        key: &str,
        data: crate::boundary::json::OwnedDocument,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if key == "pending_compact_write" && self.fail_guard_write.load(Ordering::SeqCst) {
            return Err(io_error(std::io::Error::from(
                std::io::ErrorKind::PermissionDenied,
            )));
        }
        if key == AUX
            && data.contains_key("discarded")
            && self.fail_discard_marker.load(Ordering::SeqCst)
        {
            return Err(GatewayError::new(
                ErrorKind::Internal,
                "test discard replacement cannot be written",
            ));
        }
        self.disk.write_aux_owned(key, data, cancel).await?;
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
    text_counts_at_refresh: Mutex<Vec<usize>>,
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
            text_counts_at_refresh: Mutex::new(Vec::new()),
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
        Ok(TailUpdate::Events(
            next.into_iter().map(Into::into).collect(),
        ))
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
        let text_count = self
            .bus
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.request_id == cut.context.request_id && event.kind == "text")
            .count();
        self.text_counts_at_refresh.lock().unwrap().push(text_count);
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
    AnthropicOverflow,
    Raw(String),
    Truncated {
        prefix: String,
        disconnect: Arc<Gate>,
    },
    Stalled(Arc<Gate>, &'static str),
    ToolAfterGate(Arc<Gate>),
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
    let anthropic = headers.contains_key("anthropic-version");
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
        Some(Reply::Overflow) => return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":{"code":"context_length_exceeded","message":"maximum context length exceeded"}})),
        ).into_response(),
        Some(Reply::AnthropicOverflow) => {
            assert!(anthropic && stream);
            let draft_frame = json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"draft from old attempt"}});
            let error = json!({"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: upstream private context details"}});
            let events = format!("data: {draft_frame}\n\nevent: error\ndata: {error}\n\n");
            return Response::builder().header("content-type", "text/event-stream").body(Body::from(events)).unwrap();
        }
        Some(Reply::ToolAfterGate(gate)) => {
            gate.block().await;
            let delta = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"removed-by-update","function":{"name":"Write","arguments":"{}"}}]}}]});
            let stop = json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":12,"completion_tokens":2}});
            return Response::builder().header("content-type", "text/event-stream")
                .body(Body::from(format!("data: {delta}\n\ndata: {stop}\n\ndata: [DONE]\n\n"))).unwrap();
        }
        Some(Reply::Raw(body)) => return Response::builder().header("content-type", "text/event-stream")
            .body(Body::from(body)).unwrap(),
        Some(Reply::Truncated { prefix, disconnect }) => {
            let advertised = prefix.len() + 200;
            let chunks = async_stream::stream! {
                yield Ok::<_, std::io::Error>(Bytes::from(prefix));
                disconnect.block().await;
                yield Err(std::io::Error::other("fixture closed an incomplete HTTP body"));
            };
            return Response::builder()
                .header("content-type", "text/event-stream")
                .header("content-length", advertised)
                .header("connection", "close")
                .body(Body::from_stream(chunks)).unwrap();
        }
        Some(Reply::Stalled(gate, first)) => {
            let chunks = async_stream::stream! {
                yield Ok::<_, std::io::Error>(Bytes::from_static(first.as_bytes()));
                gate.block().await;
            };
            return Response::builder().header("content-type", "text/event-stream")
                .body(Body::from_stream(chunks)).unwrap();
        }
        Some(Reply::Fail) | None => return (StatusCode::INTERNAL_SERVER_ERROR, "synthetic upstream fault").into_response(),
    };
    if anthropic && stream {
        let events = [
            json!({"type":"message_start","message":{"usage":{"input_tokens":input - 4,"cache_read_input_tokens":4}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}),
            json!({"type":"message_stop"}),
        ];
        return Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from(
                events
                    .iter()
                    .map(|event| format!("data: {event}\n\n"))
                    .collect::<String>(),
            ))
            .unwrap();
    }
    if anthropic {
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

async fn reload_loopback_config(config: &Arc<crate::config::ConfigService>) {
    let before = config.current().unwrap().generation();
    let report = config.reload().await.unwrap();
    assert!(
        report
            .results
            .iter()
            .any(|step| step.name == "config.yaml" && step.ok)
    );
    assert_eq!(config.current().unwrap().generation(), before + 1);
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
  - name: revoked
  - name: revoked-followup
  - name: final-clipped-text
  - name: double-overflow-openai
  - name: reload-aside
- name: retries
  protocol: openai
  base_url: http://{addr}/v1
  api_key: compact-test-key
  max_retries: 1
  max_retry_delay: 0
  timeout_total: 10
  models:
  - name: truncated-tools
  - name: transport
  - name: transport-retry-ack
  - name: openai-error-eof
  - name: openai-error-done
  - name: interrupted-stream
- name: anthropic
  protocol: anthropic
  base_url: http://{addr}
  api_key: compact-test-key
  max_retries: 1
  max_retry_delay: 0
  models:
  - name: anthropic
- name: anthropic-terminal
  protocol: anthropic
  base_url: http://{addr}
  api_key: compact-test-key
  max_retries: 0
  timeout_total: 10
  models:
  - name: terminal-failure
  - name: terminal-cancel
  - name: terminal-overflow-cancel
  - name: sse-draft
  - name: sse-draft-no-owner
  - name: double-overflow-anthropic-draft
- name: anthropic-retries
  protocol: anthropic
  base_url: http://{addr}
  api_key: compact-test-key
  max_retries: 1
  max_retry_delay: 0
  timeout_total: 10
  models:
  - name: incomplete
  - name: interrupted-retry
  - name: anthropic-sse-overflow
  - name: terminal-incomplete-cancel
  - name: final-incomplete-anthropic
  - name: double-overflow-anthropic
- name: backed-off
  protocol: openai
  base_url: http://{addr}/v1
  api_key: compact-test-key
  max_retries: 1
  max_retry_delay: 5
  models:
  - name: transport-backoff-cancel
  - name: transport-retry-ack-cancel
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
    for (model, budget) in [
        ("sse-draft", 0),
        ("sse-draft-no-owner", 0),
        ("double-overflow-anthropic-draft", 0),
        ("double-overflow-anthropic", 1),
        ("double-overflow-openai", 0),
    ] {
        let binding = config.model(model).unwrap();
        let provider = config.provider(&binding.provider_name).unwrap();
        assert_eq!(
            RetryPolicy::from_config(&provider)
                .unwrap()
                .max_retries
                .as_u64()
                .unwrap(),
            budget,
            "{model}"
        );
        assert_eq!(
            provider
                .options
                .get("timeout_total")
                .and_then(Value::as_f64),
            Some(10.0),
            "{model}"
        );
    }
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
    let factory = new_integrated(
        AgentDependencies {
            config: boot.source.clone(),
            provider: provider.port.clone(),
            tools: fixture.tools.clone(),
            cache: ledger.clone(),
            spills: ports,
        },
        boot.service.clone(),
        owner.clone(),
        Arc::default(),
    )
    .unwrap();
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
        vec![
            Reply::Fail,
            Reply::Complete("<summary>anthropic summary</summary>", 0),
        ],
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
    assert_eq!(anthropic.len(), 2);
    assert_eq!(anthropic[0], anthropic[1]);
    assert_eq!(anthropic[0]["stream"], false);
    {
        let events = fixture.bus.events.lock().unwrap();
        let notices: Vec<_> = events
            .iter()
            .filter(|event| event.request_id == "manual" && event.kind == "notice")
            .collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].fields["attempt"], 1);
        assert_eq!(notices[0].fields["max_attempts"], 1);
        assert_eq!(notices[0].fields["retry_in_s"], 0.0);
        assert!(
            !notices[0].fields["message"]
                .as_str()
                .unwrap()
                .contains("synthetic upstream fault")
        );
    }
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
        ("anthropic-sse-overflow", true, true),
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
    for scenario in [
        "incomplete",
        "truncated-tools",
        "transport",
        "interrupted-retry",
        "interrupted-stream",
        "transport-backoff-cancel",
    ] {
        real_retry_and_cancel(
            scenario,
            &root,
            &boot.service,
            &provider.port,
            &upstream_state,
        )
        .await;
    }
    real_terminal_draft_refresh(&root, &boot.service, &provider.port, &upstream_state).await;
    real_permission_change(&root, &boot.service, &provider.port, &upstream_state).await;
    real_reload_during_tool_reminder(&root, &boot.service, &provider.port, &upstream_state).await;
    real_error_during_cancel(&root, &boot.service, &provider.port, &upstream_state).await;
    real_structured_error_during_cancel(&root, &boot.service, &provider.port, &upstream_state)
        .await;
    real_retry_waits_for_draft_reset_ack(&root, &boot.service, &upstream_state).await;
    real_openai_error_termination(&root, &boot.service, &provider.port, &upstream_state).await;
    assert!(
        upstream_state
            .scripts
            .lock()
            .unwrap()
            .values()
            .all(VecDeque::is_empty)
    );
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
    provider.shutdown.shutdown().await.unwrap();
    stop.cancel();
    server.await.unwrap().unwrap();
}

async fn real_openai_error_termination(
    root: &Path,
    config: &Arc<crate::config::ConfigService>,
    provider: &Arc<dyn ModelProvider>,
    upstream: &Upstream,
) {
    for (model, ends_with_done) in [("openai-error-eof", false), ("openai-error-done", true)] {
        let fixture = Fixture::new(Vec::new());
        let factory = integrated_fixture(&fixture, root, config, provider.clone());
        let mut opts = settings();
        opts.model = config.current().unwrap().model(model).unwrap();
        let cancel = CancellationToken::new();
        let mut agent = factory
            .open_controlled(session(&fixture, fixture.log.clone(), opts), &cancel)
            .await
            .unwrap();
        let text = json!({"choices":[{"index":0,"delta":{"content":"ordinary answer"},"finish_reason":"length"}],"usage":{"prompt_tokens":17,"completion_tokens":1}});
        let error =
            json!({"error":{"code":"context_length_exceeded","message":"context length exceeded"}});
        let mut frames = format!("data: {text}\n\nevent: error\ndata: {error}\n\n");
        if ends_with_done {
            frames.push_str("data: [DONE]\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"after done\"}}]}\n\n");
        }
        upstream.script(model, true, vec![Reply::Raw(frames)]);
        let result = settled(agent.run_turn(fixture.input(model), cancel).await);
        assert_eq!(result["result"], "ordinary answer");
        assert_eq!(result["num_turns"], 1);
        assert_eq!(
            result["usage"],
            json!({"input_tokens":17,"output_tokens":1,"cached_tokens":0})
        );
        let requests = upstream.requests_for(model);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["stream"], true);
        assert_eq!(fixture.tools.invocations.load(Ordering::SeqCst), 0);
        assert!(!fixture.bus.kinds().contains(&"notice".into()));
        let rows = fixture.log.all().await;
        let assistant = rows
            .iter()
            .filter(|row| row["role"] == "assistant")
            .collect::<Vec<_>>();
        assert_eq!(assistant.len(), 1);
        assert_eq!(
            assistant[0]["content_blocks"],
            json!([{"type":"text","text":"ordinary answer"}])
        );
        assert_eq!(assistant[0]["stop_reason"], "length");
        assert!(!rows.iter().any(|row| {
            row.get("sender")
                .is_some_and(|sender| sender == "compaction")
        }));
        Box::new(agent).close().await.unwrap();
    }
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
async fn manual_discard_fences_pending_when_unlink_and_marker_both_fail() {
    let f = Fixture::new(vec![]);
    let cancel = CancellationToken::new();
    let rows = seed(
        &f.log,
        vec![
            storage_user("kept", None),
            storage_assistant("before compaction", vec![], 100),
        ],
    )
    .await;
    let pending = aux_for(&rows, "[Compact] must not return");
    f.log
        .write_aux(AUX, pending.clone(), &cancel)
        .await
        .unwrap();
    let log = Arc::new(ObservedDisk::new(f.log.clone()));
    let factory = factory_for(&f);
    let mut agent = factory
        .open_runtime(session(&f, log.clone(), tiny_window()), None, &cancel)
        .await
        .unwrap();
    log.fail_unlink.store(true, Ordering::SeqCst);
    log.fail_discard_marker.store(true, Ordering::SeqCst);
    let failure = agent
        .compact(context("manual"), None, cancel.clone())
        .await
        .unwrap_err();
    assert_eq!(failure.kind, ErrorKind::Conflict);
    assert_eq!(
        failure.detail,
        "could not confirm pending compaction discard; retry"
    );
    assert!(agent.control().request_snapshot().is_ok());
    assert!(
        agent
            .pending_cut(&context("live"), 0, true, &cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        log.read_aux(AUX, &cancel).await.unwrap(),
        Some(pending.into())
    );
    assert!(
        log.read_aux("pending_compact_write", &cancel)
            .await
            .unwrap()
            .is_some()
    );
    assert!(f.provider.requests.lock().unwrap().is_empty());
    drop(agent);

    let mut reopened = factory
        .open_runtime(session(&f, log.clone(), tiny_window()), None, &cancel)
        .await
        .unwrap();
    assert!(
        reopened
            .pending_cut(&context("reopen"), 0, true, &cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(f.log.all().await, rows);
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
        Some(pending.clone().into())
    );
    assert!(owner.cuts.lock().unwrap().is_empty());
    assert!(f.provider.requests.lock().unwrap().is_empty());
    owner.done(&f, &error).await;
    *f.log.fault.lock().unwrap() = Some(("uncertain-input", Fault::Uncertain));
    assert!(
        matches!(agent.run_turn(f.input("uncertain-input"), cancel.clone()).await, Err(error) if error.kind == ErrorKind::WriteUncertain)
    );
    assert!(agent.control().request_snapshot().is_err());
    assert_eq!(
        log.read_aux(AUX, &cancel).await.unwrap(),
        Some(pending.into())
    );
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
    assert_eq!(log.reads.load(Ordering::SeqCst), 1);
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
    Factory::new(
        AgentDependencies {
            config: Arc::new(Config(object(json!({"steer": true, "retries": 1})))),
            provider: f.provider.clone(),
            tools: f.tools.clone(),
            cache: ports.clone(),
            spills: ports,
        },
        None,
        Arc::default(),
    )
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

#[tokio::test]
async fn tool_pair_recovery_waits_for_confirmed_tail_and_reuses_only_results() {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("effect", "write")]),
        text("next"),
    ]);
    let owner = Arc::new(RefreshOwner::new(&fixture));
    let cancel = CancellationToken::new();
    let mut agent = factory_for(&fixture)
        .open_runtime(
            session(&fixture, fixture.log.clone(), settings()),
            Some(owner.clone()),
            &cancel,
        )
        .await
        .unwrap();
    *fixture.log.fault.lock().unwrap() = Some(("assistant", Fault::Rollback));
    fixture.log.additional_faults.store(1, Ordering::SeqCst);
    let first = settled(
        agent
            .run_turn(fixture.input("failed-pair"), cancel.clone())
            .await,
    );
    assert_eq!(first["subtype"], "error_during_execution");
    assert!(first["errors"][0].as_str().unwrap().contains("effect"));
    assert!(agent.control().request_snapshot().is_err());
    assert_eq!(fixture.tools.invocations.load(Ordering::SeqCst), 1);
    assert!(
        fixture
            .log
            .all()
            .await
            .iter()
            .all(|record| record["role"] != "tool")
    );
    owner.done(&fixture, &first).await;
    let confirmed = fixture.log.all().await.last().unwrap()["uuid"].clone();
    let second = settled(agent.run_turn(fixture.input("next-turn"), cancel).await);
    assert_eq!(second["result"], "next");
    let records = fixture.log.all().await;
    let saved = records
        .iter()
        .find(|row| row["role"] == "assistant")
        .unwrap();
    assert_eq!(saved["parent_uuid"], confirmed);
    assert_eq!(
        records.iter().filter(|row| row["role"] == "tool").count(),
        1
    );
    assert_eq!(fixture.tools.invocations.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.provider.requests.lock().unwrap().len(), 2);
    assert_chain(&records);
    let cuts = owner.cuts.lock().unwrap();
    assert_eq!(cuts.len(), 2);
    assert!(
        cuts.iter()
            .all(|(cut, _)| cut.cause == RefreshCause::ToolPair)
    );
    assert_eq!(cuts[0].0.context.request_id, "failed-pair");
    assert_eq!(cuts[1].0.context.request_id, "next-turn");
}

#[tokio::test]
async fn background_failures_report_again_after_a_successful_candidate() {
    let f = Fixture::new(vec![vec![], text("<summary>ready</summary>"), vec![]]);
    let cancel = CancellationToken::new();
    seed(
        &f.log,
        vec![
            storage_user("before", None),
            storage_assistant("measurement", vec![], 100),
        ],
    )
    .await;
    let log = Arc::new(ObservedDisk::new(f.log.clone()));
    let mut agent = factory_for(&f)
        .open_runtime(session(&f, log.clone(), tiny_window()), None, &cancel)
        .await
        .unwrap();
    let failed = context("worker-failed");
    agent.prepare_window(&failed, false, &cancel).await.unwrap();
    assert!(
        agent
            .pending_cut(&failed, 0, true, &cancel)
            .await
            .unwrap()
            .is_none()
    );
    let restored = context("restored");
    agent
        .prepare_window(&restored, false, &cancel)
        .await
        .unwrap();
    let pending = log.pending().await;
    assert!(
        pending["compact_content"]
            .as_str()
            .unwrap()
            .contains("ready")
    );
    agent.stop_compaction(&restored, true).await.unwrap();
    assert!(f.log.read_aux(AUX, &cancel).await.unwrap().is_none());
    let next = context("worker-failed-after-success");
    agent.prepare_window(&next, false, &cancel).await.unwrap();
    assert!(
        agent
            .pending_cut(&next, 0, true, &cancel)
            .await
            .unwrap()
            .is_none()
    );
    let events = f.bus.events.lock().unwrap();
    let warnings: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "notice")
        .collect();
    assert_eq!(warnings.len(), 2);
    assert_eq!(warnings[0].request_id, "worker-failed");
    assert_eq!(warnings[1].request_id, "worker-failed-after-success");
    assert!(
        warnings
            .iter()
            .all(|warning| warning.fields["message"] == "后台上下文压缩失败，当前上下文已保留。")
    );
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
        assert_eq!(log.read_aux(AUX, &cancel).await.unwrap(), Some(data.into()));
        assert_eq!(
            log.read_aux("pending_compact_write", &cancel)
                .await
                .unwrap()
                .unwrap()["discarded"],
            f.log.all().await[rows.len()]["uuid"]
        );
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
async fn torn_compact_with_an_unwritable_discard_guard_reopens_and_can_apply_a_new_candidate() {
    let f = Fixture::new(vec![text("<summary>new summary</summary>")]);
    let cancel = CancellationToken::new();
    let rows = seed(
        &f.log,
        vec![
            storage_user("keep", None),
            storage_assistant("measurement", vec![], 100),
        ],
    )
    .await;
    let pending = aux_for(&rows, "[Compact] interrupted");
    f.log
        .write_aux(AUX, pending.clone(), &cancel)
        .await
        .unwrap();
    let log = Arc::new(ObservedDisk::new(f.log.clone()));
    let factory = factory_for(&f);
    let mut agent = factory
        .open_runtime(session(&f, log.clone(), tiny_window()), None, &cancel)
        .await
        .unwrap();
    log.torn_rows.store(1, Ordering::SeqCst);
    assert!(matches!(
        agent.run_turn(f.input("torn"), cancel.clone()).await,
        Err(error) if error.kind == ErrorKind::WriteUncertain
    ));
    Box::new(agent).close().await.unwrap();
    let torn = f.log.all().await[rows.len()]["uuid"].clone();
    log.fail_guard_write.store(true, Ordering::SeqCst);
    let mut reopened = factory
        .open_runtime(session(&f, log.clone(), tiny_window()), None, &cancel)
        .await
        .unwrap();
    let snapshot = reopened.control().request_snapshot().unwrap();
    assert_eq!(
        snapshot.prefix.messages[1].uuid.as_deref(),
        rows[0]["uuid"].as_str()
    );
    assert!(
        reopened
            .pending_cut(&context("cold"), 0, true, &cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        log.read_aux(AUX, &cancel).await.unwrap(),
        Some(pending.into())
    );
    assert!(
        log.read_aux("pending_compact_write", &cancel)
            .await
            .unwrap()
            .is_none()
    );

    log.fail_guard_write.store(false, Ordering::SeqCst);
    let retry = context("fresh");
    reopened
        .prepare_window(&retry, false, &cancel)
        .await
        .unwrap();
    let cut = reopened
        .pending_cut(&retry, 0, true, &cancel)
        .await
        .unwrap()
        .unwrap();
    reopened
        .apply_pending(&retry, cut, Vec::new(), &cancel)
        .await
        .unwrap();
    Box::new(reopened).close().await.unwrap();
    let physical = f.log.all().await;
    assert_eq!(&physical[..rows.len()], &rows);
    let compact = &physical[rows.len() + 1];
    assert_ne!(compact["uuid"], torn);
    assert_eq!(compact["sender"], "compaction");
    let unique = physical
        .iter()
        .map(|row| row["uuid"].as_str().unwrap())
        .collect::<HashSet<_>>();
    assert_eq!(unique.len(), physical.len());
    let reopened = factory
        .open_runtime(session(&f, log, tiny_window()), None, &cancel)
        .await
        .unwrap();
    assert_eq!(
        reopened
            .control()
            .request_snapshot()
            .unwrap()
            .prefix
            .messages[1]
            .uuid
            .as_deref(),
        compact["uuid"].as_str()
    );
    Box::new(reopened).close().await.unwrap();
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
    assert_eq!(
        f.log.read_aux(AUX, &cancel).await.unwrap(),
        Some(pending.into())
    );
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
    let mut streaming = vec![if model == "sse-clear" {
        Reply::Overflow
    } else {
        Reply::AnthropicOverflow
    }];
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
    let requests = upstream.requests_for(model);
    if !draft || bridge {
        assert_eq!(
            requests
                .iter()
                .map(|request| request["stream"].as_bool().unwrap())
                .collect::<Vec<_>>(),
            [true, false, true]
        );
        assert!(
            requests[2]["messages"]
                .to_string()
                .contains("recovered SSE")
        );
    }
    if draft {
        assert!(f.bus.kinds().contains(&"text".into()));
    }
    if bridge {
        let cuts = owner.cuts.lock().unwrap();
        assert!(matches!(
            cuts[0].0.cause,
            RefreshCause::ProviderRetry {
                attempt: Some(_),
                ..
            }
        ));
        assert_eq!(cuts[1].0.cause, RefreshCause::Compaction);
    }
    assert!(!f.bus.kinds().contains(&"session_history_refreshed".into()));
    assert!(!f.bus.kinds().contains(&"notice".into()) || !bridge);
    assert!(!f.log.all().await.iter().any(|row| {
        row.get("content_blocks")
            .is_some_and(|blocks| blocks.to_string().contains("draft from old attempt"))
    }));
    agent.close().await.unwrap();
}

fn new_with_history_owner(
    deps: AgentDependencies,
    owner: Arc<dyn HistoryOwner>,
) -> Arc<dyn AgentFactory> {
    let mut factory = Factory::new(deps, None, Arc::default());
    factory.owner = Some(owner);
    Arc::new(factory)
}

async fn real_retry_and_cancel(
    scenario: &str,
    root: &Path,
    config: &Arc<crate::config::ConfigService>,
    provider: &Arc<dyn ModelProvider>,
    upstream: &Upstream,
) {
    const PARTIAL: &str = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"discarded draft\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"not-complete\",",
        "\"function\":{\"name\":\"Write\",\"arguments\":\"{\"}}]}}]}\n\n",
    );
    const INCOMPLETE_ANTHROPIC: &str = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"discarded draft\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"not-complete\",\"name\":\"Write\",\"input\":{}}}\n\n",
    );
    let fixture = Fixture::new(Vec::new());
    let owner = Arc::new(RefreshOwner::new(&fixture));
    let ports = Arc::new(OptionalPorts {
        path: root.join("spill"),
        fail_spill: false,
    });
    let factory = new_integrated(
        AgentDependencies {
            config: config.clone(),
            provider: provider.clone(),
            tools: fixture.tools.clone(),
            cache: ports.clone(),
            spills: ports,
        },
        config.clone(),
        owner.clone(),
        Arc::default(),
    )
    .unwrap();
    let mut opts = settings();
    opts.model = config.current().unwrap().model(scenario).unwrap();
    opts.tool_refs.clear();
    let rules = fixture.temp.path().join("retry-rules.md");
    tokio::fs::write(&rules, "rules before retry")
        .await
        .unwrap();
    opts.rule_patterns.push("retry-rules.md".into());
    opts.workspace = Some(fixture.temp.path().to_owned());
    let cancel = CancellationToken::new();
    let mut agent = factory
        .open_controlled(
            session(&fixture, fixture.log.clone(), opts.clone()),
            &cancel,
        )
        .await
        .unwrap();
    let control = agent.session_control();
    let refresh = Arc::new(Gate::default());
    let stalled = Arc::new(Gate::default());
    let disconnect = Arc::new(Gate::default());
    let mut replies = vec![match scenario {
        "transport" | "transport-backoff-cancel" => Reply::Truncated {
            prefix: PARTIAL.into(),
            disconnect: disconnect.clone(),
        },
        "truncated-tools" => Reply::Raw(format!("{PARTIAL}data: [DONE]\n\n")),
        "interrupted-stream" => Reply::Stalled(stalled.clone(), PARTIAL),
        _ => Reply::Raw(INCOMPLETE_ANTHROPIC.to_owned()),
    }];
    if matches!(scenario, "transport" | "incomplete" | "truncated-tools") {
        replies.push(Reply::Complete("replacement", 15));
    }
    upstream.script(scenario, true, replies);
    if scenario != "interrupted-stream" {
        *owner.refresh_gate.lock().unwrap() = Some(refresh.clone());
        owner.pending.lock().unwrap().push("still-queued".into());
    }
    let input = fixture.input(scenario);
    let token = cancel.clone();
    let task = tokio::spawn(async move {
        let outcome = agent.run_turn(input, token).await;
        (agent, outcome)
    });
    if matches!(scenario, "transport" | "transport-backoff-cancel") {
        disconnect.wait().await;
        fixture.bus.wait_for("tool_call_stream").await;
        disconnect.allow();
    }
    if scenario == "interrupted-stream" {
        stalled.wait().await;
        fixture.bus.wait_for("tool_call_stream").await;
        cancel.cancel();
    } else {
        refresh.wait().await;
        assert_eq!(upstream.requests_for(scenario).len(), 1);

        assert!(control.live_snapshot().blocks.is_empty());
        assert_eq!(
            fixture
                .bus
                .kinds()
                .iter()
                .filter(|kind| *kind == "text")
                .count(),
            1
        );
        {
            let cuts = owner.cuts.lock().unwrap();
            assert!(matches!(
                cuts[0].0.cause,
                RefreshCause::ProviderRetry {
                    attempt: Some(1),
                    reset: 1
                }
            ));
            assert_eq!(cuts[0].1, ["still-queued"]);
        }
        if scenario == "incomplete" {
            tokio::fs::write(&rules, "rules loaded during retry")
                .await
                .unwrap();
            reload_loopback_config(config).await;
        }
        let receipt = if scenario == "incomplete" || scenario == "transport" {
            opts.system_prompt = "settings queued at the draft cut".into();
            Some(
                control
                    .queue_configuration(
                        context("settings"),
                        ConfigurationUpdate::Settings {
                            settings: Box::new(opts),
                            rebind_tools: false,
                        },
                        CancellationToken::new(),
                    )
                    .unwrap(),
            )
        } else {
            if scenario == "interrupted-retry" {
                cancel.cancel();
            }
            None
        };
        refresh.allow();
        if scenario == "transport-backoff-cancel" {
            fixture.bus.wait_for("notice").await;
            assert_eq!(upstream.requests_for(scenario).len(), 1);
            cancel.cancel();
        }
        if scenario == "incomplete" {
            tokio::time::timeout(TIMEOUT, receipt.unwrap().confirmed())
                .await
                .unwrap()
                .unwrap();
        } else if let Some(receipt) = receipt {
            drop(receipt);
        }
    }
    let (mut agent, result) = tokio::time::timeout(TIMEOUT, task).await.unwrap().unwrap();
    let requests = upstream.requests_for(scenario);
    let rows = fixture.log.all().await;
    let assistant: Vec<_> = rows
        .iter()
        .filter(|row| row["role"] == "assistant")
        .collect();
    match scenario {
        "interrupted-retry" | "transport-backoff-cancel" => {
            assert!(matches!(result.unwrap(), TurnOutcome::Interrupted));
            assert_eq!(requests.len(), 1);
            assert!(assistant.is_empty());
        }
        "interrupted-stream" => {
            assert!(matches!(result.unwrap(), TurnOutcome::Interrupted));
            assert_eq!(requests.len(), 1);
            assert_eq!(
                assistant[0]["content_blocks"],
                json!([{"type":"text","text":"discarded draft"}])
            );
            assert_eq!(assistant[0]["stop_reason"], "interrupted");
            stalled.allow();
        }
        scenario => {
            let outcome = settled(result);
            assert_eq!(outcome["result"], "replacement");
            assert_eq!(outcome["num_turns"], 1);
            assert_eq!(
                outcome["usage"],
                json!({"input_tokens":15,"output_tokens":7,"cached_tokens":4})
            );
            assert_eq!(requests.len(), 2);
            assert_eq!(
                assistant.len(),
                if scenario == "truncated-tools" { 2 } else { 1 }
            );
            assert_eq!(
                assistant.last().unwrap()["content_blocks"],
                json!([{"type":"text","text":"replacement"}])
            );
            let visible = fixture.bus.kinds();
            assert!(!visible.contains(&"llm_call_finished".into()));
            assert!(!visible.contains(&"session_history_refreshed".into()));
            assert_eq!(fixture.tools.invocations.load(Ordering::SeqCst), 0);
            {
                let events = fixture.bus.events.lock().unwrap();
                assert_eq!(
                    events.iter().filter(|event| event.kind == "notice").count(),
                    1
                );
                let warning = events
                    .iter()
                    .position(|event| event.kind == "notice")
                    .unwrap();
                let last_text = events
                    .iter()
                    .rposition(|event| event.kind == "text")
                    .unwrap();
                assert!(warning < last_text);
                assert_eq!(events[warning].fields["attempt"], 1);
                assert_eq!(events[warning].fields["max_attempts"], 1);
                assert_eq!(events[warning].fields["retry_in_s"], 0.0);
            }
            if scenario == "transport" {
                assert_eq!(requests[0], requests[1]);
                agent.take_up_configuration().await.unwrap();
            } else if scenario == "incomplete" {
                let system = requests[1]["system"].to_string();
                assert!(system.contains("settings queued at the draft cut"));
                assert!(system.contains("rules loaded during retry"));
            } else {
                let saved = json!([{"type":"text","text":"discarded draft"}]);
                assert_eq!(assistant[0]["content_blocks"], saved);
                assert_eq!(
                    requests[1]["messages"].as_array().unwrap().last().unwrap()["content"],
                    json!([{"type":"text", "text":"discarded draft", "cache_control":{"type":"ephemeral"}}])
                );
                assert_eq!(
                    visible
                        .iter()
                        .filter(|kind| *kind == "assistant_turn")
                        .count(),
                    1
                );
            }
        }
    }
    Box::new(agent).close().await.unwrap();
}

#[tokio::test]
async fn tool_switch_requires_a_confirmed_reminder_and_uses_the_current_permissions() {
    let fixture = Fixture::new(vec![
        text("first"),
        call_script(vec![tool("remove", "write")]),
        text("continued"),
    ]);
    let factory = factory_for(&fixture);
    let token = CancellationToken::new();
    let mut options = settings();
    let mut agent = factory
        .open_controlled(
            session(&fixture, fixture.log.clone(), options.clone()),
            &token,
        )
        .await
        .unwrap();
    let result = settled(agent.run_turn(fixture.input("first"), token.clone()).await);
    fixture.owner_done(&result).await;
    let control = agent.session_control();
    let before = control.request_snapshot().unwrap();
    options.tool_refs.clear();
    *fixture.log.fault.lock().unwrap() = Some(("user", Fault::Rollback));
    assert_eq!(
        agent
            .configure(options.clone(), &token)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Internal
    );
    assert!(Arc::ptr_eq(
        &before.prefix.messages,
        &control.request_snapshot().unwrap().prefix.messages
    ));
    assert_eq!(agent.tools[0].effective_llm_name(), "Write");
    let receipt = control
        .queue_configuration(
            context("tool-change"),
            ConfigurationUpdate::Settings {
                settings: Box::new(options.clone()),
                rebind_tools: true,
            },
            token.clone(),
        )
        .unwrap();
    let resources = control
        .queue_configuration(
            context("resources"),
            ConfigurationUpdate::Resources,
            token.clone(),
        )
        .unwrap();
    agent.take_up_configuration().await.unwrap();
    receipt.confirmed().await.unwrap();
    resources.confirmed().await.unwrap();
    assert!(agent.tools.is_empty());
    let after = control.request_snapshot().unwrap();
    assert!(Arc::ptr_eq(&before.prefix.tools, &after.prefix.tools));
    assert_eq!(
        after.prefix.messages.len(),
        before.prefix.messages.len() + 1
    );
    let result = settled(
        agent
            .run_turn(fixture.input("removed"), token.clone())
            .await,
    );
    fixture.owner_done(&result).await;
    assert_eq!(fixture.tools.invocations.load(Ordering::SeqCst), 0);
    let rows = fixture.log.all().await;
    let result = rows.iter().find(|row| row["role"] == "tool").unwrap();
    assert_eq!(
        result["content"],
        "Error: unknown tool: Write, or you don't have permission to use it."
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.get("sender").is_some_and(|sender| sender == "system"))
            .count(),
        1
    );
    Box::new(agent).close().await.unwrap();
    let agent = factory
        .open_controlled(session(&fixture, fixture.log.clone(), options), &token)
        .await
        .unwrap();
    assert!(
        agent
            .control()
            .request_snapshot()
            .unwrap()
            .prefix
            .tools
            .is_empty()
    );
}

#[tokio::test]
async fn unknown_tool_reminder_write_fences_until_reopen() {
    let fixture = Fixture::new(vec![text("first")]);
    let factory = factory_for(&fixture);
    let token = CancellationToken::new();
    let mut options = settings();
    let mut agent = factory
        .open_controlled(
            session(&fixture, fixture.log.clone(), options.clone()),
            &token,
        )
        .await
        .unwrap();
    let result = settled(agent.run_turn(fixture.input("first"), token.clone()).await);
    fixture.owner_done(&result).await;
    let control = agent.session_control();
    let before = control.request_snapshot().unwrap();
    options.tool_refs.clear();
    *fixture.log.fault.lock().unwrap() = Some(("user", Fault::Uncertain));
    let receipt = control
        .queue_configuration(
            context("uncertain"),
            ConfigurationUpdate::Settings {
                settings: Box::new(options.clone()),
                rebind_tools: false,
            },
            token.clone(),
        )
        .unwrap();
    assert_eq!(
        agent.take_up_configuration().await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    let error = receipt.confirmed().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::WriteUncertain);
    let recovery = error
        .source
        .unwrap()
        .downcast::<ToolChangeUncertain>()
        .unwrap();
    assert_eq!(
        fixture.log.all().await.last().unwrap()["uuid"],
        recovery.reminder_uuid
    );
    assert!(control.request_snapshot().is_err());
    assert_eq!(before.prefix.tools.len(), 1);
    assert_eq!(agent.tools.len(), 1);
    assert!(
        matches!(control.queue_configuration(context("fenced"), ConfigurationUpdate::Resources, token.clone()), Err(error) if error.kind == ErrorKind::Unavailable)
    );
    assert!(
        matches!(agent.run_turn(fixture.input("isolated"), token.clone()).await, Err(error) if error.kind == ErrorKind::WriteUncertain)
    );
    Box::new(agent).close().await.unwrap();
    let agent = factory
        .open_controlled(session(&fixture, fixture.log.clone(), options), &token)
        .await
        .unwrap();
    assert!(agent.tools.is_empty());
    assert_eq!(
        fixture
            .log
            .all()
            .await
            .iter()
            .filter(|row| row.get("sender").is_some_and(|sender| sender == "system"))
            .count(),
        1
    );
}

#[tokio::test]
async fn configuration_receipts_distinguish_cancelled_taken_and_closed() {
    let fixture = Fixture::new(Vec::new());
    let token = CancellationToken::new();
    let mut agent = factory_for(&fixture)
        .open_controlled(session(&fixture, fixture.log.clone(), settings()), &token)
        .await
        .unwrap();
    let control = agent.session_control();
    let cancelled = control
        .queue_configuration(
            context("cancelled"),
            ConfigurationUpdate::Resources,
            token.clone(),
        )
        .unwrap();
    token.cancel();
    agent.take_up_configuration().await.unwrap();
    assert_eq!(
        cancelled.confirmed().await.unwrap_err().kind,
        ErrorKind::Cancelled
    );
    let resources = control.installed_configuration().unwrap().resources;
    assert!(resources.system_prompt.starts_with("system"));
    let closed = control
        .queue_configuration(
            context("closing"),
            ConfigurationUpdate::Resources,
            CancellationToken::new(),
        )
        .unwrap();
    drop(agent);
    assert_eq!(
        closed.confirmed().await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    assert!(control.installed_configuration().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ask_claim_cannot_resolve_before_delivered_even_during_interrupt() {
    let fixture = Fixture::new(vec![call_script(vec![tool("ordered", "ask")])]);
    let cancel = CancellationToken::new();
    let mut agent = factory_for(&fixture)
        .open_controlled(session(&fixture, fixture.log.clone(), settings()), &cancel)
        .await
        .unwrap();
    let control = agent.session_control();
    let token = cancel.clone();
    let input = fixture.input("ask-origin");
    let task = tokio::spawn(async move { agent.run_turn(input, token).await });
    fixture.bus.wait_for("ask").await;
    let answer = || FeedbackAnswer {
        context: context("ask-reply"),
        tool_call_id: "ordered".into(),
        content: "approved".into(),
        origin_session_id: Some("other-session".into()),
    };
    let reply = CancellationToken::new();
    let claim = control.prepare_answer(answer(), &reply).unwrap();
    assert!(control.prepare_answer(answer(), &reply).is_err());
    claim.cancel();
    let error = control
        .prepare_answer(answer(), &reply)
        .unwrap()
        .commit_after(|_| Err(GatewayError::new(ErrorKind::Lagged, "delivery rejected")))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Lagged);
    assert!(!fixture.bus.kinds().contains(&"ask_settled".into()));
    control
        .prepare_answer(answer(), &reply)
        .unwrap()
        .commit_after(|answer| {
            assert_eq!(answer.context.request_id, "ask-reply");
            assert_eq!(answer.context.client_id.as_deref(), Some("client"));
            assert_eq!(answer.origin_session_id.as_deref(), Some("other-session"));
            cancel.cancel();
            assert!(
                control
                    .prepare_answer(
                        FeedbackAnswer {
                            context: context("racing"),
                            tool_call_id: "ordered".into(),
                            content: "other".into(),
                            origin_session_id: None,
                        },
                        &reply
                    )
                    .is_err()
            );
            fixture.bus.publish(
                Audience::Session,
                event(&answer.context, "delivered", Document::new()),
            )
        })
        .unwrap();
    assert!(matches!(
        task.await.unwrap().unwrap(),
        TurnOutcome::Interrupted
    ));
    let kinds = fixture.bus.kinds();
    let delivered = kinds.iter().position(|kind| kind == "delivered").unwrap();
    let settled = kinds.iter().position(|kind| kind == "ask_settled").unwrap();
    assert!(delivered < settled);
    assert!(control.prepare_answer(answer(), &reply).is_err());
    let rows = fixture.log.all().await;
    let settled: Vec<_> = rows
        .iter()
        .filter(|row| row.get("type").is_some_and(|kind| kind == "ask_settled"))
        .collect();
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0]["state"], "answered");
    assert_eq!(settled[0]["answer"], "approved");
}

#[tokio::test]
async fn tool_declarations_change_only_after_compaction_is_applied() {
    let fixture = Fixture::new(vec![
        text("first"),
        text("<summary>rolled back</summary>"),
        text("<summary>confirmed</summary>"),
    ]);
    let factory = factory_for(&fixture);
    let token = CancellationToken::new();
    let mut options = settings();
    let mut agent = factory
        .open_controlled(
            session(&fixture, fixture.log.clone(), options.clone()),
            &token,
        )
        .await
        .unwrap();
    let first = settled(agent.run_turn(fixture.input("first"), token.clone()).await);
    fixture.owner_done(&first).await;
    options.tool_refs.clear();
    agent.configure(options, &token).await.unwrap();
    let frozen = agent.control.request_snapshot().unwrap();
    *fixture.log.fault.lock().unwrap() = Some(("user", Fault::Rollback));
    assert!(
        agent
            .compact(context("rollback"), None, token.clone())
            .await
            .is_err()
    );
    assert!(Arc::ptr_eq(
        &frozen.prefix.tools,
        &agent.control.request_snapshot().unwrap().prefix.tools
    ));
    agent
        .compact(context("confirmed"), None, token)
        .await
        .unwrap();
    let updated = agent.control.request_snapshot().unwrap();
    assert_eq!(frozen.prefix.tools[0].effective_llm_name(), "Write");
    assert!(updated.prefix.tools.is_empty());
    assert!(updated.prefix.messages.iter().all(|message| !matches!(&message.content, ModelContent::User { text, .. } if text.starts_with("[System Reminder]"))));
}

#[tokio::test]
async fn idle_configuration_confirmed_after_cold_rewind_updates_aside_and_reminder_parent() {
    let fixture = Fixture::new(vec![text("aside answer"), text("continuation")]);
    let token = CancellationToken::new();
    let initial = seed(
        &fixture.log,
        vec![
            storage_user("keep", None),
            storage_user("discard this suffix", None),
        ],
    )
    .await;
    let owner = Arc::new(RefreshOwner::new(&fixture));
    let factory = disk_config(&fixture, owner.clone());
    let mut agent = factory
        .open(session(&fixture, fixture.log.clone(), settings()), &token)
        .await
        .unwrap();
    let mut rewound = storage_assistant("rewound boundary", vec![], 100);
    rewound.insert("parent_uuid".into(), initial[0]["uuid"].clone());
    fixture
        .log
        .append(vec![rewound.clone()], &token)
        .await
        .unwrap();
    owner.reopen.store(true, Ordering::SeqCst);
    agent.configure(settings(), &token).await.unwrap();
    let answer = factory
        .aside(
            AsideRequest {
                context: context("aside-after-rewind"),
                question: "Where am I?".into(),
                purpose: None,
                snapshot: agent.control().request_snapshot().unwrap(),
                files: Arc::new(Files(fixture.temp.path().to_owned())),
                events: fixture.bus.clone(),
            },
            token.clone(),
        )
        .await
        .unwrap();
    assert_eq!(answer["content"], "aside answer");
    let mut next = settings();
    next.tool_refs.clear();
    agent.configure(next.clone(), &token).await.unwrap();
    let rows = fixture.log.all().await;
    assert_eq!(rows.last().unwrap()["sender"], "system");
    assert_eq!(rows.last().unwrap()["parent_uuid"], rewound["uuid"]);
    assert_eq!(
        settled(
            agent
                .run_turn(fixture.input("continue"), token.clone())
                .await
        )["result"],
        "continuation"
    );
    {
        let requests = fixture.provider.requests.lock().unwrap();
        for request in &*requests {
            assert!(!request.snapshot.messages.iter().any(|message| matches!(&message.content, ModelContent::User { text, .. } if text.contains("discard this suffix"))));
            assert!(
                request
                    .snapshot
                    .messages
                    .iter()
                    .any(|message| message.uuid.as_deref() == rewound["uuid"].as_str())
            );
        }
    }
    agent.close().await.unwrap();
    let opened = factory
        .open(session(&fixture, fixture.log.clone(), next), &token)
        .await
        .unwrap();
    assert!(
        opened
            .control()
            .request_snapshot()
            .unwrap()
            .prefix
            .tools
            .is_empty()
    );
}

fn integrated_fixture(
    fixture: &Fixture,
    root: &Path,
    config: &Arc<crate::config::ConfigService>,
    provider: Arc<dyn ModelProvider>,
) -> Arc<Factory> {
    let ports = Arc::new(OptionalPorts {
        path: root.join("spill"),
        fail_spill: false,
    });
    new_integrated(
        AgentDependencies {
            config: config.clone(),
            provider,
            tools: fixture.tools.clone(),
            cache: crate::provider::cache_ledger(Db::open(Path::new(":memory:"))),
            spills: ports,
        },
        config.clone(),
        Arc::new(RefreshOwner::new(fixture)),
        Arc::default(),
    )
    .unwrap()
}

async fn real_permission_change(
    root: &Path,
    config: &Arc<crate::config::ConfigService>,
    provider: &Arc<dyn ModelProvider>,
    upstream: &Upstream,
) {
    let fixture = Fixture::new(Vec::new());
    let factory = integrated_fixture(&fixture, root, config, provider.clone());
    let mut opts = settings();
    opts.model = config.current().unwrap().model("revoked").unwrap();
    let cancel = CancellationToken::new();
    let mut agent = factory
        .open_controlled(
            session(&fixture, fixture.log.clone(), opts.clone()),
            &cancel,
        )
        .await
        .unwrap();
    let control = agent.session_control();
    let gate = Arc::new(Gate::default());
    upstream.script("revoked", true, vec![Reply::ToolAfterGate(gate.clone())]);
    upstream.script(
        "revoked-followup",
        true,
        vec![Reply::Complete("tool was rejected", 26)],
    );
    let input = fixture.input("permission-change");
    let token = cancel.clone();
    let task = tokio::spawn(async move { agent.run_turn(input, token).await });
    gate.wait().await;
    opts.model = config.current().unwrap().model("revoked-followup").unwrap();
    opts.tool_refs.clear();
    let receipt = control
        .queue_configuration(
            context("revoke-while-streaming"),
            ConfigurationUpdate::Settings {
                settings: Box::new(opts),
                rebind_tools: true,
            },
            cancel,
        )
        .unwrap();
    gate.allow();
    tokio::time::timeout(TIMEOUT, receipt.confirmed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled(task.await.unwrap())["result"], "tool was rejected");
    let rows = fixture.log.all().await;
    let tool = rows.iter().find(|row| row["role"] == "tool").unwrap();
    assert_eq!(
        tool["content"],
        "Error: unknown tool: Write, or you don't have permission to use it."
    );
    assert_eq!(fixture.tools.invocations.load(Ordering::SeqCst), 0);
    let events = fixture.bus.events.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .find(|event| event.kind == "assistant_turn")
            .unwrap()
            .fields["model"],
        "revoked"
    );
    let calls = upstream.requests_for("revoked-followup");
    assert_eq!(calls[0]["tools"][0]["function"]["name"], "Write");
}

async fn real_reload_during_tool_reminder(
    root: &Path,
    config: &Arc<crate::config::ConfigService>,
    provider: &Arc<dyn ModelProvider>,
    upstream: &Upstream,
) {
    let config_path = root.join("wing/core/config.yaml");
    let valid_config = tokio::fs::read_to_string(&config_path).await.unwrap();
    for (fault, invalid_provider) in [(None, false), (Some(Fault::Rollback), false), (None, true)] {
        let fixture = Fixture::new(Vec::new());
        let factory = integrated_fixture(&fixture, root, config, provider.clone());
        seed(&fixture.log, vec![storage_user("active", None)]).await;
        let log = Arc::new(ObservedDisk::new(fixture.log.clone()));
        let mut opts = settings();
        opts.model = config.current().unwrap().model("reload-aside").unwrap();
        opts.workspace = Some(fixture.temp.path().to_owned());
        opts.rule_patterns = vec!["rules.md".into()];
        let rules = fixture.temp.path().join("rules.md");
        tokio::fs::write(&rules, "rules before write")
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let mut agent = factory
            .open_controlled(session(&fixture, log.clone(), opts.clone()), &cancel)
            .await
            .unwrap();
        let control = agent.session_control();
        let gate = Arc::new(Gate::default());
        *log.reminder_gate.lock().unwrap() = Some(gate.clone());
        if let Some(fault) = fault {
            *fixture.log.fault.lock().unwrap() = Some(("user", fault));
        }
        opts.tool_refs.clear();
        opts.system_prompt = "changed settings".into();
        let token = cancel.clone();
        let task = tokio::spawn(async move {
            let result = agent.configure(opts, &token).await;
            (agent, result)
        });
        gate.wait().await;
        tokio::fs::write(&rules, "rules after reload")
            .await
            .unwrap();
        let generation = config.current().unwrap().generation();
        if invalid_provider {
            let line = valid_config
                .lines()
                .find(|line| line.starts_with("  base_url:"))
                .unwrap();
            tokio::fs::write(
                &config_path,
                valid_config.replacen(line, "  base_url: 'http://['", 1),
            )
            .await
            .unwrap();
        }
        reload_loopback_config(config).await;
        assert!(config.current().unwrap().generation() > generation);
        assert!(
            control
                .installed_configuration()
                .unwrap()
                .resources
                .system_prompt
                .contains("rules before write")
        );
        gate.allow();
        let (mut agent, result) = task.await.unwrap();
        if fault.is_some() {
            assert_eq!(result.unwrap_err().kind, ErrorKind::Internal);
            let rows = fixture.log.all().await;
            assert_eq!(rows.len(), 1);
        } else if invalid_provider {
            let failure = result.unwrap_err();
            assert_eq!(failure.kind, ErrorKind::Unavailable);
            let committed = failure
                .source
                .unwrap()
                .downcast::<ConfigurationCommitted>()
                .unwrap();
            let rows = fixture.log.all().await;
            assert_eq!(rows.last().unwrap()["uuid"], committed.reminder_uuid);
            assert!(agent.tools.is_empty());
            assert!(control.request_snapshot().is_err());
            tokio::fs::write(&config_path, &valid_config).await.unwrap();
            reload_loopback_config(config).await;
            agent
                .refresh_request_configuration(None, &cancel)
                .await
                .unwrap();
            let recovered = control.request_snapshot().unwrap();
            assert_eq!(recovered.prefix.tools[0].effective_llm_name(), "Write");
            assert!(
                control
                    .installed_configuration()
                    .unwrap()
                    .executable_tools
                    .is_empty()
            );
            assert_eq!(fixture.log.all().await.len(), 2);
        } else {
            result.unwrap();
            upstream.script("reload-aside", true, vec![Reply::Complete("new aside", 23)]);
            let response = factory
                .aside(
                    AsideRequest {
                        context: context("after-confirmed-reload"),
                        question: "Which rules?".into(),
                        purpose: None,
                        snapshot: control.request_snapshot().unwrap(),
                        files: Arc::new(Files(fixture.temp.path().to_owned())),
                        events: fixture.bus.clone(),
                    },
                    cancel,
                )
                .await;
            assert_eq!(response.unwrap()["content"], "new aside");
            let requests = upstream.requests_for("reload-aside");
            assert!(
                requests.last().unwrap()["messages"][0]
                    .to_string()
                    .contains("rules after reload")
            );
            let rows = fixture.log.all().await;
            assert_eq!(rows.len(), 2);
            assert_eq!(rows.last().unwrap()["sender"], "system");
        }
    }
}

struct BufferedCall {
    provider: Arc<dyn ModelProvider>,
    cancel_on_error: Option<CancellationToken>,
}

#[async_trait]
impl ModelProvider for BufferedCall {
    async fn generate(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelCall> {
        let call = self.provider.generate(request, cancel).await?;
        let frames = call.frames.collect::<Vec<_>>().await;
        let cancel_on_error = self.cancel_on_error.clone();
        let frames = stream::iter(frames).inspect(move |frame| {
            if frame.is_err()
                && let Some(cancel) = &cancel_on_error
            {
                cancel.cancel();
            }
        });
        Ok(ModelCall {
            frames: Box::pin(frames),
            progress: call.progress,
        })
    }
}

struct CancelOnText {
    bus: Arc<Bus>,
    token: CancellationToken,
}

impl EventSink for CancelOnText {
    fn publish(&self, audience: Audience, event: Event) -> Result<()> {
        if event.kind == "text" {
            self.token.cancel();
        }
        self.bus.publish(audience, event)
    }
}

async fn real_error_during_cancel(
    root: &Path,
    config: &Arc<crate::config::ConfigService>,
    provider: &Arc<dyn ModelProvider>,
    upstream: &Upstream,
) {
    for (model, interrupted) in [("terminal-failure", false), ("terminal-cancel", true)] {
        let fixture = Fixture::new(Vec::new());
        let factory = integrated_fixture(
            &fixture,
            root,
            config,
            Arc::new(BufferedCall {
                provider: provider.clone(),
                cancel_on_error: None,
            }),
        );
        let mut opts = settings();
        opts.model = config.current().unwrap().model(model).unwrap();
        opts.tool_refs.clear();
        let cancel = CancellationToken::new();
        let mut opening = session(&fixture, fixture.log.clone(), opts);
        if interrupted {
            opening.events = Arc::new(CancelOnText {
                bus: fixture.bus.clone(),
                token: cancel.clone(),
            });
        }
        let content = "partial ".repeat(70_000);
        let block = json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":content}});
        let error =
            json!({"type":"error","error":{"type":"overloaded_error","message":"overloaded"}});
        let body = format!("data: {block}\n\nevent: error\ndata: {error}\n\n");
        let mut agent = factory.open_controlled(opening, &cancel).await.unwrap();
        upstream.script(model, true, vec![Reply::Raw(body)]);
        let result = settled(agent.run_turn(fixture.input(model), cancel).await);
        assert_eq!(result["subtype"], "error_during_execution");
        assert!(result["errors"][0].as_str().unwrap().contains("overloaded"));
        let history = fixture.log.all().await;
        let assistant = history.iter().find(|row| row["role"] == "assistant");
        if interrupted {
            let row = assistant.unwrap();
            assert_eq!(row["stop_reason"], "interrupted");
            assert_eq!(row["content_blocks"][0]["text"], content);
        } else {
            assert!(assistant.is_none());
        }
    }
}

async fn real_structured_error_during_cancel(
    root: &Path,
    config: &Arc<crate::config::ConfigService>,
    provider: &Arc<dyn ModelProvider>,
    upstream: &Upstream,
) {
    for (model, overflow) in [
        ("terminal-overflow-cancel", true),
        ("terminal-incomplete-cancel", false),
    ] {
        let fixture = Fixture::new(Vec::new());
        let owner = Arc::new(RefreshOwner::new(&fixture));
        owner.pending.lock().unwrap().push("still-queued".into());
        let cancel = CancellationToken::new();
        let factory = integrated_fixture(
            &fixture,
            root,
            config,
            Arc::new(BufferedCall {
                provider: provider.clone(),
                cancel_on_error: Some(cancel.clone()),
            }),
        );
        let mut opts = settings();
        opts.model = config.current().unwrap().model(model).unwrap();
        opts.tool_refs.clear();
        let mut agent = factory
            .open_runtime(
                session(&fixture, fixture.log.clone(), opts),
                Some(owner.clone()),
                &cancel,
            )
            .await
            .unwrap();
        let reply = if overflow {
            Reply::AnthropicOverflow
        } else {
            let block = json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"discarded draft"}});
            Reply::Raw(format!("data: {block}\n\n"))
        };
        upstream.script(model, true, vec![reply]);
        let outcome = agent.run_turn(fixture.input(model), cancel).await.unwrap();
        if overflow {
            let payload = settled(Ok(outcome));
            assert_eq!(payload["subtype"], "error_during_execution");
            assert!(
                payload["errors"][0]
                    .as_str()
                    .unwrap()
                    .contains("context length exceeded")
            );
        } else {
            assert!(matches!(outcome, TurnOutcome::Interrupted));
        }
        assert_eq!(upstream.requests_for(model).len(), 1);
        assert!(fixture.bus.kinds().contains(&"text".into()));
        {
            let cuts = owner.cuts.lock().unwrap();
            let [(cut, pending)] = cuts.as_slice() else {
                panic!("expected one confirmed draft reset")
            };
            assert_eq!(cut.context.request_id, model);
            assert!(matches!(
                cut.cause,
                RefreshCause::ProviderRetry {
                    attempt: Some(1),
                    reset: 1
                }
            ));
            assert!(cut.committed_input_ids.is_empty());
            assert_eq!(pending, &[String::from("still-queued")]);
        }

        assert!(
            fixture
                .log
                .all()
                .await
                .iter()
                .all(|row| row["role"] != "assistant")
        );
        Box::new(agent).close().await.unwrap();
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RetryObservation {
    Retry {
        attempt: u32,
        notice_published: bool,
    },
    Completed,
    Cancelled,
}

struct RetryObserver {
    bus: Arc<Bus>,
    observations: mpsc::UnboundedSender<RetryObservation>,
}

impl ProviderObserver for RetryObserver {
    fn observe(&self, call: &CallIdentity, observation: CallObservation<'_>) {
        let observed = match observation {
            CallObservation::Retry(notice) => RetryObservation::Retry {
                attempt: notice.attempt,
                notice_published: self.bus.events.lock().unwrap().iter().any(|event| {
                    Some(event.request_id.as_str()) == call.request_id.as_deref()
                        && event.kind == "notice"
                        && event.fields["attempt"] == notice.attempt
                }),
            },
            CallObservation::Completed { .. } => RetryObservation::Completed,
            CallObservation::Cancelled { .. } => RetryObservation::Cancelled,
            _ => return,
        };
        self.observations.send(observed).unwrap();
    }
}

async fn real_retry_waits_for_draft_reset_ack(
    root: &Path,
    config: &Arc<crate::config::ConfigService>,
    upstream: &Upstream,
) {
    let deltas: Vec<_> = (0..9).map(|index| format!("discarded {index}")).collect();
    let sse = deltas
        .iter()
        .map(|content| {
            let delta = json!({"choices":[{"delta":{"content":content}}]});
            format!("data: {delta}\n\n")
        })
        .collect::<String>();
    for (model, cancel_at_ack) in [
        ("transport-retry-ack", false),
        ("transport-retry-ack-cancel", true),
    ] {
        let fixture = Fixture::new(Vec::new());
        let owner = Arc::new(RefreshOwner::new(&fixture));
        owner.pending.lock().unwrap().push("still-queued".into());
        let refresh = Arc::new(Gate::default());
        *owner.refresh_gate.lock().unwrap() = Some(refresh.clone());
        let (observations, mut observed) = mpsc::unbounded_channel();
        let provider = crate::provider::new_with_admin(
            config.current().unwrap(),
            1,
            Some(Arc::new(RetryObserver {
                bus: fixture.bus.clone(),
                observations,
            })),
        );
        let managed = provider.managed();
        let factory = integrated_fixture(&fixture, root, config, managed.port);
        let mut opts = settings();
        opts.model = config.current().unwrap().model(model).unwrap();
        let provider_name = opts.model.provider_name.clone();
        opts.tool_refs.clear();
        let cancel = CancellationToken::new();
        let mut agent = factory
            .open_runtime(
                session(&fixture, fixture.log.clone(), opts),
                Some(owner.clone()),
                &cancel,
            )
            .await
            .unwrap();
        let disconnect = Arc::new(Gate::default());
        let mut replies = vec![Reply::Truncated {
            prefix: sse.clone(),
            disconnect: disconnect.clone(),
        }];
        if !cancel_at_ack {
            replies.push(Reply::Complete("replacement after ACK", 19));
        }
        upstream.script(model, true, replies);
        let input = fixture.input(model);
        let turn_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            let outcome = agent.run_turn(input, turn_cancel).await;
            (agent, outcome)
        });
        disconnect.wait().await;
        fixture.bus.wait_for("text").await;
        disconnect.allow();

        // The real Retry consumer is inside draft reset, before publishing and acknowledging.
        refresh.wait().await;
        assert_eq!(provider.inflight()[&provider_name], 1);
        assert_eq!(upstream.requests_for(model).len(), 1);
        assert!(!task.is_finished());
        assert_eq!(observed.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        {
            let events = fixture.bus.events.lock().unwrap();
            let text: Vec<_> = events
                .iter()
                .filter(|event| event.kind == "text")
                .map(|event| event.fields["content"].as_str().unwrap())
                .collect();
            assert_eq!(text, deltas);
            assert!(!events.iter().any(|event| event.kind == "notice"));
        }
        {
            let cuts = owner.cuts.lock().unwrap();
            let [(cut, pending)] = cuts.as_slice() else {
                panic!("expected one confirmed draft reset")
            };
            assert_eq!(cut.context.request_id, model);
            assert!(matches!(
                cut.cause,
                RefreshCause::ProviderRetry {
                    attempt: Some(1),
                    reset: 1
                }
            ));
            assert!(cut.committed_input_ids.is_empty());
            assert_eq!(pending, &[String::from("still-queued")]);
        }
        if cancel_at_ack {
            cancel.cancel();
            assert_eq!(
                tokio::time::timeout(TIMEOUT, observed.recv())
                    .await
                    .unwrap(),
                Some(RetryObservation::Cancelled)
            );
            assert_eq!(provider.inflight()[&provider_name], 0);
            assert!(!task.is_finished());
        }
        refresh.allow();

        let (agent, outcome) = tokio::time::timeout(TIMEOUT, task).await.unwrap().unwrap();
        let rows = fixture.log.all().await;
        let requests = upstream.requests_for(model);
        if cancel_at_ack {
            assert!(matches!(outcome.unwrap(), TurnOutcome::Interrupted));
            assert!(rows.iter().all(|row| row["role"] != "assistant"));
            assert_eq!(requests.len(), 1);
            assert!(!fixture.bus.kinds().contains(&"notice".into()));
        } else {
            assert_eq!(settled(outcome)["result"], "replacement after ACK");
            assert_eq!(
                observed.try_recv(),
                Ok(RetryObservation::Retry {
                    attempt: 1,
                    notice_published: true
                })
            );
            assert_eq!(observed.try_recv(), Ok(RetryObservation::Completed));
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0], requests[1]);
            let assistant: Vec<_> = rows
                .iter()
                .filter(|row| row["role"] == "assistant")
                .collect();
            assert_eq!(assistant.len(), 1);
            assert_eq!(
                assistant[0]["content_blocks"],
                json!([{"type":"text","text":"replacement after ACK"}])
            );
        }
        assert_eq!(observed.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        assert_eq!(provider.inflight()[&provider_name], 0);
        Box::new(agent).close().await.unwrap();
        managed.shutdown.shutdown().await.unwrap();
    }
}

async fn real_terminal_draft_refresh(
    root: &Path,
    config: &Arc<crate::config::ConfigService>,
    provider: &Arc<dyn ModelProvider>,
    upstream: &Upstream,
) {
    for model in [
        "final-clipped-text",
        "final-incomplete-anthropic",
        "double-overflow-openai",
        "double-overflow-anthropic",
        "double-overflow-anthropic-draft",
    ] {
        let fixture = Fixture::new(Vec::new());
        let owner = Arc::new(RefreshOwner::new(&fixture));
        let factory = new_integrated(
            AgentDependencies {
                config: config.clone(),
                provider: provider.clone(),
                tools: fixture.tools.clone(),
                cache: crate::provider::cache_ledger(Db::open(Path::new(":memory:"))),
                spills: Arc::new(OptionalPorts {
                    path: root.join("spill"),
                    fail_spill: false,
                }),
            },
            config.clone(),
            owner.clone(),
            Arc::default(),
        )
        .unwrap();
        *owner.pending.lock().unwrap() = vec!["another-input".into()];
        let overflow = model.starts_with("double-overflow");
        let clipped = model == "final-clipped-text";
        let (replies, cuts) = if overflow {
            seed(
                &fixture.log,
                vec![
                    storage_user("older context", None),
                    storage_assistant("old answer", vec![], 25),
                ],
            )
            .await;
            upstream.script(
                model,
                false,
                vec![Reply::Complete(
                    "<summary>one confirmed compact</summary>",
                    23,
                )],
            );
            if model == "double-overflow-openai" {
                (vec![Reply::Overflow, Reply::Overflow], 1)
            } else {
                (vec![Reply::AnthropicOverflow, Reply::AnthropicOverflow], 3)
            }
        } else if clipped {
            let frame = json!({"choices":[{"delta":{"content":"saved clipped text", "tool_calls":[{"index":0,"id":"partial","function":{"name":"Write","arguments":"{"}}]}}]});
            (vec![Reply::Raw(format!("data: {frame}\n\n"))], 1)
        } else {
            let frame = json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"discarded incomplete response"}});
            let raw = format!("data: {frame}\n\n");
            (vec![Reply::Raw(raw.clone()), Reply::Raw(raw)], 2)
        };
        upstream.script(model, true, replies);
        let mut opts = settings();
        opts.model = config.current().unwrap().model(model).unwrap();
        let cancel = CancellationToken::new();
        let mut agent = factory
            .open_controlled(session(&fixture, fixture.log.clone(), opts), &cancel)
            .await
            .unwrap();
        let gate = Arc::new(Gate::default());
        if clipped {
            *owner.refresh_gate.lock().unwrap() = Some(gate.clone());
        }
        let control = agent.session_control();
        let input = fixture.input(model);
        let task = tokio::spawn(async move {
            let outcome = agent.run_turn(input, cancel).await;
            Box::new(agent).close().await.unwrap();
            outcome
        });
        if clipped {
            gate.wait().await;
            assert!(
                !fixture
                    .log
                    .all()
                    .await
                    .iter()
                    .any(|row| row.get("type").is_some_and(|kind| kind == "turn_result"))
            );
            gate.allow();
        }
        let result = settled(tokio::time::timeout(TIMEOUT, task).await.unwrap().unwrap());
        assert_eq!(result["subtype"], "error_during_execution");
        let detail = result["errors"][0].as_str().unwrap();
        let (expected_requests, expected_error) = if overflow {
            (3, "context length exceeded")
        } else if clipped {
            (1, "text was saved")
        } else {
            (2, "invalid generation")
        };
        assert!(detail.contains(expected_error), "{detail}");
        assert_eq!(upstream.requests_for(model).len(), expected_requests);
        let rows = fixture.log.all().await;
        assert_eq!(rows.last().unwrap()["type"], "turn_result");
        let rows = rows
            .iter()
            .map(|row| serde_json::to_string(row).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!rows.contains("discarded"));
        assert!(!rows.contains("draft from old attempt"));
        assert_eq!(rows.contains("saved clipped text"), clipped);
        if overflow {
            let requests = upstream.requests_for(model);
            assert_eq!(
                requests
                    .iter()
                    .map(|request| request["stream"].as_bool().unwrap())
                    .collect::<Vec<_>>(),
                [true, false, true]
            );
            assert!(
                requests[2]["messages"]
                    .to_string()
                    .contains("one confirmed compact")
            );
            assert!(
                !requests[2]["messages"]
                    .to_string()
                    .contains("draft from old attempt")
            );
        }
        assert_eq!(fixture.tools.invocations.load(Ordering::SeqCst), 0);
        assert!(control.live_snapshot().blocks.is_empty());
        let refreshes = owner.cuts.lock().unwrap();
        assert_eq!(refreshes.len(), cuts);
        assert!(
            refreshes
                .iter()
                .all(|(cut, pending)| cut.committed_input_ids.is_empty()
                    && pending == &["another-input"])
        );
        let final_cause = &refreshes.last().unwrap().0.cause;
        if model == "double-overflow-openai" {
            assert!(matches!(final_cause, RefreshCause::Compaction));
            assert_eq!(*owner.text_counts_at_refresh.lock().unwrap(), [0]);
        } else if overflow {
            let [(before, _), (compact, _), (after, _)] = refreshes.as_slice() else {
                panic!("expected three ordered refreshes for {model}");
            };
            assert!(matches!(
                before.cause,
                RefreshCause::ProviderRetry {
                    attempt: Some(1),
                    ..
                }
            ));
            assert!(matches!(compact.cause, RefreshCause::Compaction));
            assert!(matches!(
                after.cause,
                RefreshCause::ProviderRetry {
                    attempt: Some(1),
                    ..
                }
            ));
            assert_eq!(
                *owner.text_counts_at_refresh.lock().unwrap(),
                [1, 1, 2],
                "{model}"
            );
            let events = fixture.bus.events.lock().unwrap();
            let drafts: Vec<_> = events.iter().filter(|event| event.kind == "text").collect();
            assert_eq!(drafts.len(), 2, "{model}");
            for draft in drafts {
                assert_eq!(draft.fields["content"], "draft from old attempt", "{model}");
            }
        } else {
            assert!(matches!(
                final_cause,
                RefreshCause::ProviderRetry {
                    attempt: Some(1),
                    ..
                }
            ));
        }
    }
}

struct HeldProvider {
    inner: Arc<FakeProvider>,
    entered: Notify,
    release: CancellationToken,
}

#[async_trait]
impl ModelProvider for HeldProvider {
    async fn generate(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelCall> {
        self.entered.notify_one();
        tokio::select! {
            () = cancel.cancelled() => Err(cancelled()),
            () = self.release.cancelled() => self.inner.generate(request, cancel).await,
        }
    }
}

#[tokio::test]
async fn background_compaction_enters_for_nine_sids_and_closes_independently() {
    let cancel = CancellationToken::new();
    let mut running = Vec::new();
    for index in 0..9 {
        let summary = format!("summary for session {index}");
        let fixture = Fixture::new(vec![text(&format!("<summary>{summary}</summary>"))]);
        seed(
            &fixture.log,
            vec![
                storage_user("before", None),
                storage_assistant("measurement", vec![], 100),
            ],
        )
        .await;
        let provider = Arc::new(HeldProvider {
            inner: fixture.provider.clone(),
            entered: Notify::new(),
            release: CancellationToken::new(),
        });
        let mut factory = factory_for(&fixture);
        Arc::get_mut(&mut factory.deps).unwrap().provider = provider.clone();
        let mut session = session(&fixture, fixture.log.clone(), tiny_window());
        session.session_id = format!("compact-{index}");
        let context = RequestContext {
            session_id: session.session_id.clone(),
            ..context("background")
        };
        let mut agent = factory.open_runtime(session, None, &cancel).await.unwrap();
        agent
            .prepare_window(&context, false, &cancel)
            .await
            .unwrap();
        tokio::time::timeout(TIMEOUT, provider.entered.notified())
            .await
            .unwrap_or_else(|_| panic!("SID {index} did not enter Generate"));
        agent
            .prepare_window(&context, false, &cancel)
            .await
            .unwrap();
        running.push((fixture, provider, agent, context, summary));
    }
    let (closed, provider, agent, _, _) = running.remove(0);
    Box::new(agent).close().await.unwrap();
    assert!(provider.inner.requests.lock().unwrap().is_empty());
    assert!(closed.log.read_aux(AUX, &cancel).await.unwrap().is_none());
    for (fixture, provider, mut agent, context, summary) in running {
        provider.release.cancel();
        let cut = agent
            .pending_cut(&context, 0, true, &cancel)
            .await
            .unwrap()
            .unwrap();
        agent
            .apply_pending(&context, cut, Vec::new(), &cancel)
            .await
            .unwrap();
        assert_eq!(provider.inner.requests.lock().unwrap().len(), 1);
        let history = fixture.log.all().await;
        assert_eq!(
            history
                .iter()
                .filter(|row| row
                    .get("sender")
                    .is_some_and(|sender| sender == "compaction"))
                .count(),
            1
        );
        assert!(history.iter().any(|row| {
            row.get("content")
                .and_then(Value::as_str)
                .is_some_and(|body| body.contains(&summary))
        }));
        assert!(fixture.log.read_aux(AUX, &cancel).await.unwrap().is_none());
        Box::new(agent).close().await.unwrap();
    }
}

#[tokio::test]
async fn seventeen_rewrites_cross_the_write_boundary_before_the_first_returns() {
    let cancel = CancellationToken::new();
    let mut running = Vec::new();
    for index in 0..17 {
        let fixture = Fixture::new(vec![text("<summary>rewrite finished</summary>")]);
        seed(&fixture.log, vec![storage_user("before", None)]).await;
        let log = Arc::new(ObservedDisk::new(fixture.log.clone()));
        let gate = Arc::new(Gate::default());
        *log.write_gate.lock().unwrap() = Some(gate.clone());
        let mut session = session(&fixture, log, settings());
        session.session_id = format!("rewrite-{index}");
        let context = RequestContext {
            session_id: session.session_id.clone(),
            ..context("manual")
        };
        let mut agent = factory_for(&fixture)
            .open_runtime(session, None, &cancel)
            .await
            .unwrap();
        let child = cancel.clone();
        let mut task = tokio::spawn(async move {
            let receipt = agent.manual_compact(&context, None, &child).await;
            (agent, receipt)
        });
        tokio::select! {
            () = gate.wait() => {},
            result = &mut task => panic!("rewrite {index} exited before write acknowledgement: {:?}", result.unwrap().1),
        }
        running.push((fixture, gate, task));
    }
    for (fixture, gate, task) in running {
        gate.allow();
        let (agent, receipt) = task.await.unwrap();
        assert!(receipt.is_ok(), "{receipt:?}");
        let history = fixture.log.all().await;
        assert_eq!(
            history
                .iter()
                .filter(|row| row
                    .get("sender")
                    .is_some_and(|sender| sender == "compaction"))
                .count(),
            1
        );
        assert!(history.iter().any(|row| {
            row.get("content")
                .and_then(Value::as_str)
                .is_some_and(|body| body.contains("rewrite finished"))
        }));
        Box::new(agent).close().await.unwrap();
    }
}

#[tokio::test]
async fn manual_compaction_keeps_a_summary_larger_than_four_mib() {
    let summary = format!("{}last summary λ", "s".repeat(4 * 1024 * 1024));
    let fixture = Fixture::new(vec![text(&format!("<summary>{summary}</summary>"))]);
    let cancel = CancellationToken::new();
    seed(&fixture.log, vec![storage_user("before summary", None)]).await;
    let mut agent = fixture.open(settings()).await;
    agent
        .compact(context("large-summary"), None, cancel)
        .await
        .unwrap();
    let rows = fixture.log.all().await;
    let root = rows
        .iter()
        .find(|row| {
            row.get("sender")
                .is_some_and(|sender| sender == "compaction")
        })
        .unwrap();
    assert!(root["content"].as_str().unwrap().contains(&summary));
    agent.close().await.unwrap();
    let reopened = fixture.open(settings()).await;
    let prefix = reopened.control().request_snapshot().unwrap().prefix;
    assert!(prefix.messages.iter().any(|message| matches!(&message.content, ModelContent::User { text, .. } if text.contains(&summary))));
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn configured_tool_spill_uses_character_threshold_and_unclamped_preview() {
    for (policy, expected_preview) in [
        (json!({"max_length": null}), false),
        (json!({"max_length": -1}), false),
        (json!({"max_length": 100_000, "keep_chars": 9_000}), true),
        (json!({"max_length": 2_000_000}), false),
    ] {
        let fixture = Fixture::new(vec![call_script(vec![tool("huge", "huge")]), text("done")]);
        let mut factory = factory_for(&fixture);
        Arc::get_mut(&mut factory.deps).unwrap().config = Arc::new(Config(object(
            json!({"tool_result_truncate": policy, "retries": 1, "steer": true}),
        )));
        let cancel = CancellationToken::new();
        let mut agent = factory
            .open_runtime(
                session(&fixture, fixture.log.clone(), settings()),
                None,
                &cancel,
            )
            .await
            .unwrap();
        let result = settled(
            agent
                .run_turn(fixture.input("spilled-according-to-config"), cancel)
                .await,
        );
        assert_eq!(result["result"], "done");
        let history = fixture.log.all().await;
        let row = history.iter().find(|row| row["role"] == "tool").unwrap();
        let content = row["content"].as_str().unwrap();
        if expected_preview {
            let mut lines = content.split('\n');
            assert_eq!(lines.next().unwrap().chars().count(), 9_000);
            assert!(
                lines
                    .next()
                    .unwrap()
                    .starts_with("... [truncated, original length: 1920000 chars")
            );
            assert_eq!(lines.next().unwrap().chars().count(), 9_000);
            assert_eq!(
                tokio::fs::metadata(fixture.temp.path().join("spill"))
                    .await
                    .unwrap()
                    .len(),
                2_240_000
            );
        } else {
            assert!(content == "λ-body".repeat(320_000));
            assert!(!fixture.temp.path().join("spill").exists());
        }
    }
}

#[tokio::test]
async fn owner_settings_supersede_queued_changes_after_an_inflight_receipt() {
    let fixture = Fixture::new(vec![]);
    let stop = CancellationToken::new();
    seed(&fixture.log, vec![storage_user("existing history", None)]).await;
    let log = Arc::new(ObservedDisk::new(fixture.log.clone()));
    let gate = Arc::new(Gate::default());
    *log.reminder_gate.lock().unwrap() = Some(gate.clone());
    let factory = factory_for(&fixture);
    let mut agent = factory
        .open_runtime(session(&fixture, log, settings()), None, &stop)
        .await
        .unwrap();
    let control = agent.session_control();
    let mut first = settings();
    first.tool_refs.clear();
    let a = control
        .queue_configuration(
            context("a"),
            ConfigurationUpdate::Settings {
                settings: Box::new(first.clone()),
                rebind_tools: true,
            },
            stop.clone(),
        )
        .unwrap();
    let writer = tokio::spawn(async move {
        let result = agent.take_up_configuration().await;
        (agent, result)
    });
    gate.wait().await;
    let b = control
        .queue_configuration(context("b"), ConfigurationUpdate::Resources, stop.clone())
        .unwrap();
    let c = control
        .queue_configuration(context("c"), ConfigurationUpdate::Resources, stop.clone())
        .unwrap();
    let mut owner = settings();
    owner.tool_refs = vec!["Edit".into()];
    owner.system_prompt = "confirmed owner generation".into();
    let prepared = control
        .prepare_restriction(&first, owner, &stop)
        .await
        .unwrap();
    let mut waiting = Box::pin(control.lock_owner_settings(&stop));
    assert!(futures_util::poll!(&mut waiting).is_pending());
    gate.allow();
    let (mut agent, result) = writer.await.unwrap();
    result.unwrap();
    a.confirmed().await.unwrap();
    let serial = waiting.await.unwrap();
    control.commit_owner_settings(context("owner"), prepared);
    drop(serial);
    for receipt in [b, c] {
        assert_eq!(
            receipt.confirmed().await.unwrap_err().kind,
            ErrorKind::Conflict
        );
    }
    agent.take_up_configuration().await.unwrap();
    let installed = control.installed_configuration().unwrap();
    assert_eq!(installed.executable_tools[0].effective_llm_name(), "Edit");
    assert!(
        installed
            .resources
            .system_prompt
            .starts_with("confirmed owner generation")
    );
    let pending = control
        .queue_configuration(
            context("pending-close"),
            ConfigurationUpdate::Resources,
            stop,
        )
        .unwrap();
    Box::new(agent).close().await.unwrap();
    assert_eq!(
        pending.confirmed().await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    assert!(control.request_snapshot().is_err());
}

#[tokio::test]
async fn compact_node_and_json_aux_can_independently_exceed_old_byte_limits() {
    for (body, min_aux, max_node) in [
        ("n".repeat(16 * 1024 * 1024 + 1), 0, usize::MAX),
        (
            "\u{1}".repeat(6 * 1024 * 1024),
            32 * 1024 * 1024 + 1,
            16 * 1024 * 1024,
        ),
    ] {
        let fixture = Fixture::new(vec![text("<summary>ready</summary>")]);
        let stop = CancellationToken::new();
        let source = seed(
            &fixture.log,
            vec![
                storage_user(&body, Some("user")),
                storage_assistant("measurement", vec![], 100),
            ],
        )
        .await;
        let log = Arc::new(ObservedDisk::new(fixture.log.clone()));
        let mut agent = factory_for(&fixture)
            .open_runtime(session(&fixture, log.clone(), tiny_window()), None, &stop)
            .await
            .unwrap();
        let context = context("compact-long-shape");
        agent.prepare_window(&context, false, &stop).await.unwrap();
        let pending = log.pending().await;
        let content = pending["compact_content"].as_str().unwrap();
        assert!(content.contains(&body));
        assert!(content.len() <= max_node);
        let encoded = tokio::fs::metadata(fixture.log.path.with_file_name("pending_compact.json"))
            .await
            .unwrap()
            .len();
        assert!(encoded >= min_aux as u64);
        let cut = agent
            .pending_cut(&context, 0, true, &stop)
            .await
            .unwrap()
            .unwrap();
        agent
            .apply_pending(&context, cut, Vec::new(), &stop)
            .await
            .unwrap();
        assert!(fixture.log.read_aux(AUX, &stop).await.unwrap().is_none());
        let rows = fixture.log.all().await;
        assert_eq!(&rows[..source.len()], source.as_slice());
        assert!(
            rows[source.len()]["content"]
                .as_str()
                .unwrap()
                .contains(&body)
        );
        Box::new(agent).close().await.unwrap();
    }
}

#[tokio::test]
async fn cold_pending_candidate_accepts_long_history_id_and_persists_the_cut() {
    let fixture = Fixture::new(vec![]);
    let stop = CancellationToken::new();
    let mut first = storage_user("the original query", None);
    first["uuid"] = json!("i".repeat(1025));
    let rows = seed(
        &fixture.log,
        vec![first, storage_assistant("old flow", vec![], 100)],
    )
    .await;
    fixture
        .log
        .write_aux(AUX, aux_for(&rows[..1], "candidate loaded"), &stop)
        .await
        .unwrap();
    let mut agent = factory_for(&fixture)
        .open_runtime(
            session(&fixture, fixture.log.clone(), tiny_window()),
            None,
            &stop,
        )
        .await
        .unwrap();
    let context = context("accept-long-uuid");
    let cut = agent
        .pending_cut(&context, 0, true, &stop)
        .await
        .unwrap()
        .unwrap();
    agent
        .apply_pending(&context, cut, Vec::new(), &stop)
        .await
        .unwrap();
    assert!(fixture.log.read_aux(AUX, &stop).await.unwrap().is_none());
    let physical = fixture.log.all().await;
    assert!(physical.iter().any(|row| {
        row.get("content")
            .and_then(Value::as_str)
            .is_some_and(|text| text.contains("candidate loaded"))
    }));
    Box::new(agent).close().await.unwrap();
}

#[tokio::test]
#[ignore = "loads seventeen independent 16 MiB pending candidates; run with --ignored"]
async fn resident_pending_compaction_candidates_cross_the_old_global_budget() {
    let stop = CancellationToken::new();
    let mut agents = Vec::new();
    for index in 0..17 {
        let fixture = Fixture::new(vec![]);
        let rows = seed(&fixture.log, vec![storage_user("before compact", None)]).await;
        let summary = "c".repeat(16 * 1024 * 1024 - 64);
        fixture
            .log
            .write_aux(AUX, aux_for(&rows, &summary), &stop)
            .await
            .unwrap();
        let mut session = session(&fixture, fixture.log.clone(), tiny_window());
        session.session_id = format!("resident-candidate-{index}");
        let context = RequestContext {
            session_id: session.session_id.clone(),
            ..context("load-candidate")
        };
        let agent = factory_for(&fixture)
            .open_runtime(session, None, &stop)
            .await
            .unwrap();
        agents.push((agent, context, fixture));
    }
    for (agent, context, _) in &mut agents {
        assert_eq!(
            agent.pending_cut(context, 0, true, &stop).await.unwrap(),
            Some(1)
        );
    }
    for (mut agent, context, fixture) in agents {
        agent
            .apply_pending(&context, 1, Vec::new(), &stop)
            .await
            .unwrap();
        assert!(fixture.log.read_aux(AUX, &stop).await.unwrap().is_none());
        Box::new(agent).close().await.unwrap();
    }
}
