use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{OriginalUri, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::StreamExt;
use serde_json::json;
use tempfile::TempDir;
use tokio::{
    net::TcpListener,
    sync::{Notify, oneshot},
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};

use crate::{
    boundary::{
        Document, Managed,
        config::{
            AgentTemplate, ConfigSnapshot, ModelBinding, Paths, ProviderConfig, ProviderProtocol,
        },
        event::{Audience, Event},
        model::{
            CachePart, ContentBlock, ModelContent, ModelMessage, RequestSnapshot, ToolCall,
            ToolDefinition,
        },
        provider::{
            CacheObservation, FailureClass, ModelCall, ModelFrame, ModelLease, ModelProgress,
            ModelRequest, ProviderCall, ProviderFrame, StreamSnapshot, ToolDelta, Usage,
        },
        services::MemoryAccess,
        storage::{Database, HistoryLog, SqliteJob},
    },
    provider, storage,
};

use super::*;
use crate::services::open_memory_with_dream;

const WAIT: Duration = Duration::from_secs(5);
const IDLE: Duration = Duration::from_millis(35);
const SID: &str = "dream-file";
const MODEL: &str = "probe/dream";

fn doc(value: Value) -> Document {
    let Value::Object(document) = value else {
        panic!("expected JSON object")
    };
    document
}

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/base.json")).unwrap()
}

struct Config {
    provider: Arc<ProviderConfig>,
    effective: Document,
}

struct Source(Arc<Config>);

impl ConfigSource for Source {
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        Ok(self.0.clone())
    }
}

impl ConfigSnapshot for Config {
    fn provider(&self, name: &str) -> Result<Arc<ProviderConfig>> {
        assert_eq!(name, "dream-test");
        Ok(self.provider.clone())
    }
    fn effective(&self) -> &Document {
        &self.effective
    }
    fn model(&self, id: &str) -> Result<ModelBinding> {
        assert_eq!(id, "dream-alias");
        Ok(ModelBinding {
            model_id: Some(id.into()),
            model_name: "accepted/dream".into(),
            provider_name: self.provider.name.clone(),
            display_name: None,
            vision: false,
            context_window_tokens: 100_000,
            keep_recent_tokens: 5_000,
        })
    }
    fn template(&self, _: Option<&str>) -> Result<AgentTemplate> {
        unreachable!()
    }
    fn expand_prompt(&self, _: &str, _: &str) -> Option<String> {
        unreachable!()
    }
}

fn config(idle: Value, address: String) -> Arc<Source> {
    config_options(
        idle,
        address,
        json!({"max_retries":0, "timeout_first_chunk":2}),
    )
}

fn config_options(idle: Value, address: String, options: Value) -> Arc<Source> {
    protocol_config(idle, address, options, ProviderProtocol::OpenAi)
}

fn protocol_config(
    idle: Value,
    address: String,
    options: Value,
    protocol: ProviderProtocol,
) -> Arc<Source> {
    Arc::new(Source(Arc::new(Config {
        effective: doc(json!({"memory":{"dream_idle_seconds":idle}})),
        provider: Arc::new(ProviderConfig {
            extensions_from_catalog: false,
            name: "dream-test".into(),
            protocol,
            base_url: address,
            api_key: "synthetic-dream-test-key".into(),
            options: doc(options),
        }),
    })))
}

fn user(text: &str) -> ModelMessage {
    ModelMessage {
        content: ModelContent::User {
            text: text.into(),
            media: Vec::new(),
            origin_session_id: None,
        },
        uuid: Some("last-user".into()),
    }
}

fn snapshot(files: Arc<dyn SessionFiles>) -> DreamSnapshot {
    DreamSnapshot {
        request: AgentRequestSnapshot {
            prefix: RequestSnapshot {
                messages: vec![
                    ModelMessage {
                        uuid: None,
                        content: ModelContent::System("instructions".into()),
                    },
                    user("task prompt"),
                    ModelMessage {
                        uuid: Some("final-assistant".into()),
                        content: ModelContent::Assistant(vec![ContentBlock::Text("main 6".into())]),
                    },
                ]
                .into(),
                tools: vec![ToolDefinition {
                    name: "Read".into(),
                    namespace: "default".into(),
                    llm_name: None,
                    description: "Read a file".into(),
                    params: Vec::new(),
                    strict_args: true,
                }]
                .into(),
                cache_parts: Arc::from([]),
            },
            model: ModelBinding {
                model_id: None,
                model_name: MODEL.into(),
                provider_name: "dream-test".into(),
                display_name: None,
                vision: true,
                context_window_tokens: 100_000,
                keep_recent_tokens: 5_000,
            },
            thinking: None,
            reasoning_effort: Some("low".into()),
        },
        files,
        workspace: Some("/fixture/workspace".into()),
        message_uuid: Some("final-assistant".into()),
        stream: true,
        cache_probe: true,
    }
}

struct Env {
    _dir: TempDir,
    paths: Paths,
    store: storage::Storage,
    config: Arc<Source>,
}

impl Env {
    async fn new(config: Arc<Source>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            core: dir.path().join("core"),
            sessions: dir.path().join("sessions"),
        };
        let store = storage::open(paths.clone(), CancellationToken::new())
            .await
            .unwrap();
        Self {
            _dir: dir,
            paths,
            store,
            config,
        }
    }

    async fn memory(&self, db: Arc<dyn Database>) -> (Managed<dyn MemoryAccess>, DreamMemory) {
        open_memory_with_dream(self.config.clone(), db, self.store.memory_reads.clone())
            .await
            .unwrap()
    }

    async fn file(&self, id: &str) -> (Arc<dyn SessionFiles>, Arc<dyn HistoryLog>) {
        let stop = CancellationToken::new();
        let stored = self.store.file.claim(id, &stop).await.unwrap();
        let files = self.store.file.files(&stored, &stop).await.unwrap();
        let history = self.store.file.open_log(&stored, &stop).await.unwrap();
        (files, history)
    }
}

struct Worker {
    service: Arc<DreamService>,
    stop: CancellationToken,
    worker: JoinHandle<Result<()>>,
}

impl Worker {
    async fn start(service: Arc<DreamService>) -> Self {
        let stop = CancellationToken::new();
        let worker = tokio::spawn({
            let service = service.clone();
            let stop = stop.clone();
            async move { service.run(stop).await }
        });
        timeout(WAIT, service.wait_started(&stop))
            .await
            .unwrap()
            .unwrap();
        Self {
            service,
            stop,
            worker,
        }
    }

    fn session(
        &self,
        sid: &str,
        files: &Arc<dyn SessionFiles>,
        log: &Arc<EventLog>,
    ) -> DreamSession {
        let files = files.clone();
        self.service
            .session(sid.into(), true, log.clone(), move || {
                Ok(snapshot(files.clone()))
            })
            .unwrap()
    }

    async fn finish(self) {
        self.stop.cancel();
        timeout(WAIT, self.worker).await.unwrap().unwrap().unwrap();
    }
}

#[derive(Default)]
struct EventLog {
    entries: Mutex<Vec<Event>>,
    changed: Notify,
    reject_next: AtomicBool,
}

impl EventSink for EventLog {
    fn publish(&self, audience: Audience, event: Event) -> Result<()> {
        assert!(matches!(audience, Audience::Session));
        if self.reject_next.swap(false, Ordering::Relaxed) {
            return Err(GatewayError::new(ErrorKind::Lagged, "test slow subscriber"));
        }
        self.entries.lock().unwrap().push(event);
        self.changed.notify_waiters();
        Ok(())
    }
}

impl EventLog {
    async fn find(&self, check: impl Fn(&Event) -> bool) -> Event {
        timeout(WAIT, async {
            loop {
                let changed = self.changed.notified();
                if let Some(event) = self
                    .entries
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|event| check(event))
                    .cloned()
                {
                    return event;
                }
                changed.await;
            }
        })
        .await
        .expect("expected Dream event")
    }

    async fn kind(&self, kind: &str) -> Event {
        self.find(|event| event.kind == kind).await
    }

    async fn notice(&self, message: &str) -> Event {
        self.find(|event| event.kind == "notice" && event.fields["message"] == message)
            .await
    }

    fn count(&self, kind: &str) -> usize {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.kind == kind)
            .count()
    }
}

fn turn(session: &DreamSession, calls: usize) {
    session.start_turn();
    for _ in 0..calls {
        session.main_call_committed(&CancellationToken::new());
    }
    session.enter_idle();
}

fn wire(event: &Event, fixture: &Value) -> Value {
    assert!(event.uuid.is_none());
    assert_eq!(event.request_id.len(), 32);
    assert!(uuid::Uuid::parse_str(&event.request_id).is_ok());
    let mut fields = event.fields.clone();
    fields.insert("type".into(), event.kind.as_str().into());
    fields.insert(
        "session_id".into(),
        event.session_id.as_ref().unwrap().as_str().into(),
    );
    fields.insert("request_id".into(), fixture["request_id"].clone());
    fields.insert("created_at".into(), fixture["created_at"].clone());
    fields.into()
}

fn metrics(service: &DreamService) -> String {
    let mut output = String::new();
    service.metrics().write_prometheus(&mut output).unwrap();
    output
}

async fn wait_for_metric(service: &DreamService, sample: &str) {
    timeout(WAIT, async {
        while !metrics(service).lines().any(|line| line == sample) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect(sample);
}

struct PendingCall {
    request: ModelRequest,
    cancel: CancellationToken,
    reply: oneshot::Sender<Vec<Result<ModelFrame>>>,
}

struct Script(mpsc::UnboundedSender<PendingCall>);

struct Progress;

impl ModelProgress for Progress {
    fn snapshot(&self) -> StreamSnapshot {
        StreamSnapshot::default()
    }
}

#[async_trait]
impl ModelProvider for Script {
    async fn generate(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelCall> {
        let (reply, deliver) = oneshot::channel();
        self.0
            .send(PendingCall {
                request,
                cancel,
                reply,
            })
            .ok()
            .unwrap();
        let frames = async_stream::stream! {
            for frame in deliver.await.expect("test must settle the Provider") {
                yield frame;
            }
        };
        Ok(ModelCall {
            frames: Box::pin(frames),
            progress: Arc::new(Progress),
        })
    }
}

fn frames(text: &str, reason: &str) -> Vec<Result<ModelFrame>> {
    vec![
        Ok(ModelFrame::AttemptStarted(1)),
        Ok(ModelFrame::Completed {
            blocks: vec![ContentBlock::Text(text.into())],
            usage: Usage {
                stop_reason: Some(reason.into()),
                ..Usage::default()
            },
            tool_attempted: false,
            cache_parts: Vec::new(),
        }),
    ]
}

async fn next_call(calls: &mut mpsc::UnboundedReceiver<PendingCall>) -> PendingCall {
    timeout(WAIT, calls.recv()).await.unwrap().unwrap()
}

async fn no_call(calls: &mut mpsc::UnboundedReceiver<PendingCall>, interval: Duration) {
    assert!(timeout(interval, calls.recv()).await.is_err());
}

async fn script_worker(
    env: &Env,
    database: Arc<dyn Database>,
    deadline: Duration,
) -> (
    Managed<dyn MemoryAccess>,
    Worker,
    mpsc::UnboundedReceiver<PendingCall>,
) {
    script_worker_with(
        env,
        database,
        provider::cache_ledger(env.store.db.clone()),
        deadline,
        WRITE_OBSERVE,
    )
    .await
}

async fn script_worker_with(
    env: &Env,
    database: Arc<dyn Database>,
    ledger: Arc<dyn CacheLedger>,
    deadline: Duration,
    write_observe: Duration,
) -> (
    Managed<dyn MemoryAccess>,
    Worker,
    mpsc::UnboundedReceiver<PendingCall>,
) {
    let (memory, dream) = env.memory(database).await;
    let (send, calls) = mpsc::unbounded_channel();
    let mut service =
        DreamService::new(env.config.as_ref(), dream, Arc::new(Script(send)), ledger).unwrap();
    let execution = Arc::get_mut(&mut Arc::get_mut(&mut service).unwrap().execution).unwrap();
    execution.generation_timeout = deadline;
    execution.write_observe = write_observe;
    (memory, Worker::start(service).await, calls)
}

enum FirstReply {
    Complete(StatusCode, String),
    Truncate {
        prefix: String,
        after_delta: oneshot::Receiver<()>,
    },
}

impl FirstReply {
    fn response(self) -> Response {
        match self {
            Self::Complete(status, body) => {
                (status, [(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
            }
            Self::Truncate {
                prefix,
                after_delta,
            } => {
                let length = prefix.len() + 1;
                let body = Body::from_stream(async_stream::stream! {
                    yield Ok(Bytes::from(prefix));
                    after_delta.await.expect("client must observe the tool delta");
                    yield Err(std::io::Error::other("fixture truncated the HTTP body"));
                });
                Response::builder()
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .header(header::CONTENT_LENGTH, length)
                    .body(body)
                    .unwrap()
            }
        }
    }
}

fn anthropic_event(kind: &str, fields: Value) -> String {
    format!("event: {kind}\ndata: {fields}\n\n")
}

fn anthropic_start() -> String {
    anthropic_event(
        "message_start",
        json!({"type":"message_start","message":{
            "id":"fixture","role":"assistant","model":MODEL,"content":[],
            "usage":{"input_tokens":1000,"output_tokens":0}
        }}),
    )
}

fn anthropic_text(text: &str) -> String {
    anthropic_event(
        "content_block_start",
        json!({"type":"content_block_start","index":0,
        "content_block":{"type":"text","text":text}}),
    ) + &anthropic_event(
        "content_block_stop",
        json!({"type":"content_block_stop","index":0}),
    )
}

fn anthropic_stop() -> String {
    anthropic_event(
        "message_delta",
        json!({"type":"message_delta",
        "delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":10}}),
    ) + &anthropic_event("message_stop", json!({"type":"message_stop"}))
}

async fn start_endpoints(
    response: String,
    first_body: Option<FirstReply>,
) -> (
    String,
    mpsc::UnboundedReceiver<Value>,
    CancellationToken,
    JoinHandle<std::io::Result<()>>,
) {
    #[derive(Clone)]
    struct Replies {
        requests: mpsc::UnboundedSender<Value>,
        response: String,
        first: Arc<Mutex<Option<FirstReply>>>,
    }
    async fn chat(
        State(state): State<Replies>,
        OriginalUri(uri): OriginalUri,
        Json(request): Json<Value>,
    ) -> Response {
        let is_dream = request["messages"]
            .to_string()
            .contains("请整理这段会话最近新增的工作");
        state.requests.send(request).unwrap();
        if let Some(reply) = state.first.lock().unwrap().take() {
            return reply.response();
        }
        let content = if is_dream { &state.response } else { "main 6" };
        if uri.path() == "/v1/messages" {
            let body = anthropic_start() + &anthropic_text(content) + &anthropic_stop();
            return ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response();
        }
        let events = [
            json!({"id":"test-id","model":MODEL,"choices":[{"index":0,"delta":{"reasoning_content":"one thought"}}]}),
            json!({"id":"test-id","model":MODEL,"choices":[{"index":0,"delta":{"content":content}}]}),
            json!({"id":"test-id","model":MODEL,"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                   "usage":{"prompt_tokens":1000,"completion_tokens":10,"prompt_tokens_details":{"cached_tokens":3}}}),
        ];
        let mut body = String::new();
        for event in events {
            body.push_str(&format!("data: {event}\n\n"));
        }
        body.push_str("data: [DONE]\n\n");
        ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
    }
    let (requests, received) = mpsc::unbounded_channel();
    let router = Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/messages", post(chat))
        .with_state(Replies {
            requests,
            response,
            first: Arc::new(Mutex::new(first_body)),
        });
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let stop = CancellationToken::new();
    let server = tokio::spawn(
        axum::serve(listener, router)
            .with_graceful_shutdown(stop.clone().cancelled_owned())
            .into_future(),
    );
    (address, received, stop, server)
}

async fn head(db: &dyn Database) -> String {
    let (send, receive) = oneshot::channel();
    db.execute(
        Box::new(move |conn| {
            let head: String = conn
                .query_row(
                    "SELECT fp FROM cache_head WHERE session_id = ?",
                    [SID],
                    |row| row.get(0),
                )
                .unwrap();
            send.send(head).unwrap();
            Ok(())
        }),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    receive.await.unwrap()
}

#[tokio::test]
async fn real_provider_cache_and_sqlite_match_frozen_python_wire() {
    let base = fixture();
    let response = base["response"].as_str().unwrap();
    let (url, mut requests, http_stop, server) = start_endpoints(response.into(), None).await;
    let env = Env::new(config(json!(IDLE.as_secs_f64()), url)).await;
    let provider = provider::new(env.config.clone()).unwrap();
    let ledger = provider::cache_ledger(env.store.db.clone());
    let (memory, dream) = env.memory(env.store.memory_db.clone()).await;
    let worker = Worker::start(
        DreamService::new(
            env.config.as_ref(),
            dream,
            provider.port.clone(),
            ledger.clone(),
        )
        .unwrap(),
    )
    .await;
    let (files, history) = env.file(SID).await;
    let cancel = CancellationToken::new();
    let original = doc(json!({"role":"assistant","uuid":"final-assistant","content":"main 6"}));
    history
        .append(vec![original.clone()], &cancel)
        .await
        .unwrap();
    let log = Arc::new(EventLog::default());
    let session = worker.session(SID, &files, &log);

    let frozen = snapshot(files);
    let mut main = frozen.request.prefix.clone();
    main.messages = main.messages[..2].to_vec().into();
    let mut call = provider
        .port
        .generate(
            ModelRequest {
                snapshot: main,
                tail: None,
                model: frozen.request.model,
                session_id: Some(SID.into()),
                media: Some(frozen.files),
                thinking: frozen.request.thinking,
                reasoning_effort: frozen.request.reasoning_effort,
                stream: frozen.stream,
                cache_probe: frozen.cache_probe,
            },
            cancel.child_token(),
        )
        .await
        .unwrap();
    let mut recorded = false;
    while let Some(frame) = call.frames.next().await {
        if let ModelFrame::Completed {
            usage, cache_parts, ..
        } = frame.unwrap()
        {
            ledger
                .record(
                    CacheObservation {
                        session_id: SID.into(),
                        parts: cache_parts,
                        purpose: "main".into(),
                        model: MODEL.into(),
                        provider: "dream-test".into(),
                        prompt_tokens: usage.prompt_tokens,
                        cached_tokens: usage.cached_tokens,
                        advance_head: true,
                    },
                    &cancel,
                )
                .await
                .unwrap()
                .unwrap();
            recorded = true;
        }
    }
    assert!(recorded);
    let main_head = head(env.store.db.as_ref()).await;
    let mut main_request = requests.recv().await.unwrap();
    turn(&session, 5);
    assert!(timeout(IDLE * 2, requests.recv()).await.is_err());
    let t0 = Instant::now();
    turn(&session, 1);
    let mut dream_request = timeout(WAIT, requests.recv()).await.unwrap().unwrap();
    assert!(t0.elapsed() >= IDLE);
    let main_messages = main_request
        .as_object_mut()
        .unwrap()
        .remove("messages")
        .unwrap();
    let dream_messages = dream_request
        .as_object_mut()
        .unwrap()
        .remove("messages")
        .unwrap();
    assert_eq!(main_request, dream_request);
    let messages = dream_messages.as_array().unwrap();
    assert_eq!(messages[0], main_messages[0]);
    assert_eq!(messages[1], json!({"role":"user", "content":"task prompt"}));
    assert_eq!(
        main_messages[1],
        json!({"role":"user", "content":[{
            "type":"text", "text":"task prompt", "cache_control":{"type":"ephemeral"}
        }]})
    );
    assert_eq!(messages[2]["content"], "main 6");
    assert_eq!(
        messages[3],
        json!({"role":"user","content":[{
            "type":"text", "text":base["tails"]["6"], "cache_control":{"type":"ephemeral"}
        }]})
    );

    let saved = log.notice("记忆整理已保存 2 条。").await;
    let received = log.entries.lock().unwrap().clone();
    assert_eq!(received.len(), 5);
    let correlation = &received[0].request_id;
    for (event, expected) in received.iter().zip(base["events"].as_array().unwrap()) {
        assert_eq!(&event.request_id, correlation);
        let mut actual = wire(event, expected);
        let mut expected = expected.clone();
        if event.kind == "aside_done" {
            for sample in [&mut actual, &mut expected] {
                assert!(sample["duration_ms"].is_u64());
                assert!(sample["cache_expected_tokens"].is_u64());
                assert!(!sample["cache_verdict"].as_str().unwrap().is_empty());
                let map = sample.as_object_mut().unwrap();
                for field in ["duration_ms", "cache_expected_tokens", "cache_verdict"] {
                    map.remove(field);
                }
            }
        }
        assert_eq!(actual, expected);
    }
    assert_eq!(&saved.request_id, correlation);
    assert_eq!(
        ledger.report(SID, 10, &cancel).await.unwrap()["calls"][0]["purpose"],
        "aside:dream"
    );
    assert_eq!(head(env.store.db.as_ref()).await, main_head);
    let records: Vec<_> = history
        .records(cancel.clone())
        .await
        .unwrap()
        .map(|value| value.unwrap())
        .collect()
        .await;
    assert_eq!(records, [original]);
    let mut stored = memory
        .port
        .query(doc(json!({"text":"zeolite policy"})), &cancel)
        .await
        .unwrap();
    let note = &mut stored["items"][0];
    let time = note["ts"].as_str().unwrap().to_owned();
    assert!(chrono::DateTime::parse_from_rfc3339(&time).is_ok());
    note["ts"] = base["search"]["items"][0]["ts"].clone();
    assert_eq!(Value::Object(stored), base["search"]);
    let update = memory
        .port
        .write(
            "update",
            doc(json!({"id":2,"content":"Updated opal setup"})),
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(update["source"], "dream");
    assert!(update["updated_at"].is_string());
    let rejected = memory
        .port
        .write(
            "create",
            doc(json!({"content":"x","summary":"y","source":"dream"})),
            &cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(rejected.kind, ErrorKind::InvalidInput);
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"saved\"} 1",
    )
    .await;
    assert_eq!(worker.service.metrics().aside_started(), 1);
    assert_eq!(worker.service.metrics().aside_finished()[0], ("success", 1));
    assert!(metrics(&worker.service).contains("wing_dream_notes_total{outcome=\"inserted\"} 2"));

    worker.finish().await;
    provider.shutdown.shutdown().await.unwrap();
    memory.shutdown.shutdown().await.unwrap();
    env.store.shutdown.shutdown().await.unwrap();
    let reopened = storage::open(env.paths, CancellationToken::new())
        .await
        .unwrap();
    let memory = crate::services::open_memory(
        env.config,
        reopened.memory_db.clone(),
        reopened.memory_reads.clone(),
    )
    .await
    .unwrap();
    let mut detail = memory
        .port
        .query(doc(json!({"id":1})), &cancel)
        .await
        .unwrap();
    assert_eq!(detail["ts"], time);
    detail.insert("ts".into(), base["detail"]["ts"].clone());
    assert_eq!(Value::Object(detail), base["detail"]);
    assert_eq!(
        memory
            .port
            .write("delete", doc(json!({"id":2})), &cancel)
            .await
            .unwrap(),
        2
    );
    memory.shutdown.shutdown().await.unwrap();
    reopened.shutdown.shutdown().await.unwrap();
    http_stop.cancel();
    timeout(WAIT, server).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn idle_windows_follow_turn_interrupt_compaction_and_reset() {
    let env = Env::new(config(json!(IDLE.as_secs_f64()), String::new())).await;
    let (memory, worker, mut calls) = script_worker(&env, env.store.memory_db.clone(), WAIT).await;
    let (files, _) = env.file(SID).await;
    let log = Arc::new(EventLog::default());
    assert!(
        worker
            .service
            .session(SID.into(), false, log.clone(), || unreachable!())
            .is_none()
    );
    let file = worker.session(SID, &files, &log);
    let another = worker.session("other", &files, &log);
    turn(&file, 6);
    file.pause_idle_for_compaction();
    no_call(&mut calls, IDLE * 2).await;
    file.resume_idle_after_compaction();
    no_call(&mut calls, IDLE / 2).await;
    file.leave_idle();
    file.start_turn();
    no_call(&mut calls, IDLE * 2).await;
    let interrupt = file.interrupting();
    turn(&file, 1);
    drop(interrupt);
    file.enter_idle();
    no_call(&mut calls, IDLE * 2).await;
    file.reset();
    turn(&file, 5);
    no_call(&mut calls, IDLE * 2).await;
    turn(&file, 1);
    let active = next_call(&mut calls).await;
    assert!(file.has_active());
    let mut active_request = active.request;
    let ModelContent::User { text, .. } = active_request.tail.take().unwrap().content else {
        panic!("expected user tail")
    };
    assert_eq!(text, fixture()["tails"]["6"]);
    turn(&another, 6);
    no_call(&mut calls, IDLE * 2).await;
    assert!(!another.has_active());
    another.close().await;
    file.leave_idle();
    file.start_turn();
    assert!(!active.cancel.is_cancelled());
    active.reply.send(frames("[]", "stop")).ok().unwrap();
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"empty\"} 1",
    )
    .await;
    no_call(&mut calls, IDLE * 2).await;
    assert_eq!(log.count("aside_started"), 1);
    assert_eq!(log.count("notice"), 0);
    worker.finish().await;
    memory.shutdown.shutdown().await.unwrap();
    env.store.shutdown.shutdown().await.unwrap();
}

#[test]
fn ready_dream_reply_is_saved_while_the_runtime_blocking_worker_is_held() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            let env = Env::new(config(json!(IDLE.as_secs_f64()), String::new())).await;
            let (memory, worker, mut calls) =
                script_worker(&env, env.store.memory_db.clone(), WAIT).await;
            let (files, _) = env.file(SID).await;
            let log = Arc::new(EventLog::default());
            let session = worker.session(SID, &files, &log);
            turn(&session, 6);
            let call = next_call(&mut calls).await;

            let (entered, running) = oneshot::channel();
            let (release, finish) = std::sync::mpsc::channel();
            let holder = tokio::task::spawn_blocking(move || {
                entered.send(()).unwrap();
                let _ = finish.recv();
            });
            running.await.unwrap();
            call.reply
                .send(frames(
                    r#"[{"summary":"isolated response","content":"confirmed dream body"}]"#,
                    "stop",
                ))
                .ok()
                .unwrap();
            wait_for_metric(
                &worker.service,
                "wing_dream_notes_total{outcome=\"inserted\"} 1",
            )
            .await;
            let rows = memory
                .port
                .query(Document::new(), &CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(rows["items"][0]["summary"], "isolated response");
            assert!(!holder.is_finished());
            release.send(()).unwrap();
            holder.await.unwrap();
            worker.finish().await;
            memory.shutdown.shutdown().await.unwrap();
            env.store.shutdown.shutdown().await.unwrap();
        });
}

#[tokio::test]
async fn invalid_and_empty_replies_do_not_write_and_failed_windows_are_reconsidered() {
    let env = Env::new(config(json!(IDLE.as_secs_f64()), String::new())).await;
    let (memory, worker, mut calls) = script_worker(&env, env.store.memory_db.clone(), WAIT).await;
    let (files, _) = env.file(SID).await;
    let log = Arc::new(EventLog::default());
    let session = worker.session(SID, &files, &log);
    let good = r#"{"summary":"acceptable","content":"candidate"}"#;
    let malformed = [
        format!(r#"[{good},{{"summary":"first","summary":"second","content":"candidate"}}]"#),
        format!(r#"[{good},{{"summary":"extra","content":"text","ignored":true}}]"#),
        format!(r#"[{good},{{"summary":"spaces","content":"\u001c"}}]"#),
        format!(r#"[{good},{{"summary":"nul","content":"a\u0000b"}}]"#),
        format!(r#"[{good},{{"summary":1,"content":"candidate"}}]"#),
        format!(r#"[{good},{{"summary":"lonely"}}]"#),
        format!(
            r#"[{good},{{"summary":"{}","content":"candidate"}}]"#,
            "界".repeat(241)
        ),
        format!(
            r#"[{good},{{"summary":"limit","content":"{}"}}]"#,
            "界".repeat(8193)
        ),
        format!(r#"[{good},["array","entry"]]"#),
        format!("[{good},{good},{good},{good}]"),
        format!("[{good}]trailing"),
        format!("```json\n[{good}]\n```"),
        good.to_string(),
    ];
    for (index, content) in malformed.iter().enumerate() {
        turn(&session, 6);
        let call = next_call(&mut calls).await;
        if index == 1 {
            let ModelContent::User { text, .. } = call.request.tail.unwrap().content else {
                panic!("expected user tail")
            };
            assert_eq!(text, fixture()["tails"]["12"]);
        }
        call.reply.send(frames(content, "stop")).ok().unwrap();
        wait_for_metric(
            &worker.service,
            &format!(
                "wing_dream_finished_total{{outcome=\"invalid\"}} {}",
                index + 1
            ),
        )
        .await;
    }
    turn(&session, 6);
    next_call(&mut calls)
        .await
        .reply
        .send(frames(&format!("[{good}]"), "length"))
        .ok()
        .unwrap();
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"invalid\"} 14",
    )
    .await;

    turn(&session, 6);
    let call = next_call(&mut calls).await;
    let mut reply = frames(&format!("[{good}]"), "end_turn");
    reply.insert(
        1,
        Ok(ModelFrame::ToolDelta(ToolDelta {
            id: "hidden".into(),
            name: "Read".into(),
            args_fragment: "{".into(),
            is_final: false,
        })),
    );
    call.reply.send(reply).ok().unwrap();
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"invalid\"} 15",
    )
    .await;

    turn(&session, 6);
    let call = next_call(&mut calls).await;
    let mut reply = frames("[]", "stop_sequence");
    let Ok(ModelFrame::Completed { blocks, .. }) = &mut reply[1] else {
        unreachable!()
    };
    blocks.push(ContentBlock::Thinking {
        text: "hidden reasoning".into(),
        signature: None,
        redacted: true,
    });
    blocks.push(ContentBlock::ToolUse(ToolCall {
        id: "ignored".into(),
        name: "Read".into(),
        arguments: Document::new(),
        arguments_error: None,
    }));
    call.reply.send(reply).ok().unwrap();
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"invalid\"} 16",
    )
    .await;
    let with_tools = log
        .find(|event| {
            event.kind == "aside_done" && event.fields["tools_ignored"] == json!(["Read"])
        })
        .await;
    assert!(!with_tools.fields.contains_key("reasoning_content"));

    turn(&session, 6);
    let call = next_call(&mut calls).await;
    call.reply.send(frames("\u{1c}", "stop")).ok().unwrap();
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"generation_error\"} 1",
    )
    .await;
    assert_eq!(
        log.kind("aside_failed").await.fields["message"],
        "model returned no text"
    );
    turn(&session, 6);
    next_call(&mut calls).await.reply.send(vec![]).ok().unwrap();
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"generation_error\"} 2",
    )
    .await;
    turn(&session, 6);
    next_call(&mut calls)
        .await
        .reply
        .send(vec![Err(GatewayError::new(
            ErrorKind::TimedOut,
            "private upstream error",
        ))])
        .ok()
        .unwrap();
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"generation_error\"} 3",
    )
    .await;
    let warning = log
        .notice("记忆整理生成失败（调用超时），未保存记录。")
        .await;
    let timeout_event = log
        .find(|event| {
            event.kind == "aside_failed" && event.fields["message"] == "model provider timed out"
        })
        .await;
    assert_eq!(warning.request_id, timeout_event.request_id);
    assert!(log.entries.lock().unwrap().iter().all(|event| {
        !event
            .fields
            .values()
            .filter_map(Value::as_str)
            .any(|value| value.contains("private upstream error"))
    }));

    turn(&session, 6);
    next_call(&mut calls)
        .await
        .reply
        .send(frames("[]", "stop_sequence"))
        .ok()
        .unwrap();
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"empty\"} 1",
    )
    .await;
    turn(&session, 6);
    let call = next_call(&mut calls).await;
    let ModelContent::User { text, .. } = call.request.tail.unwrap().content else {
        panic!("expected user tail")
    };
    assert_eq!(text, fixture()["tails"]["6"]);
    call.reply.send(frames("[]", "end_turn")).ok().unwrap();
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"empty\"} 2",
    )
    .await;
    assert_eq!(
        memory
            .port
            .query(Document::new(), &CancellationToken::new())
            .await
            .unwrap()["items"],
        json!([])
    );
    assert_eq!(
        worker.service.metrics().aside_finished(),
        [("success", 18), ("error", 3), ("cancelled", 0)]
    );
    worker.finish().await;
    memory.shutdown.shutdown().await.unwrap();
    env.store.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelled_transport_pauses_other_sessions_until_real_exit_and_discards_late_output() {
    let env = Env::new(config(json!(IDLE.as_secs_f64()), String::new())).await;
    let (memory, worker, mut calls) = script_worker(&env, env.store.memory_db.clone(), WAIT).await;
    let (files, _) = env.file(SID).await;
    let original_log = Arc::new(EventLog::default());
    let other_log = Arc::new(EventLog::default());
    let first = worker.session(SID, &files, &original_log);
    let second = worker.session("other", &files, &other_log);
    turn(&first, 6);
    let late = next_call(&mut calls).await;
    turn(&second, 6);
    let interrupt = first.interrupting();
    timeout(WAIT, late.cancel.cancelled()).await.unwrap();
    assert_eq!(original_log.count("aside_failed"), 0);
    assert!(first.has_active());
    assert!(!second.has_active());
    other_log
        .notice("记忆整理队列已暂停，正在等待前一批旁路退出。")
        .await;
    no_call(&mut calls, IDLE * 2).await;
    late.reply
        .send(frames(fixture()["response"].as_str().unwrap(), "stop"))
        .ok()
        .unwrap();
    other_log
        .notice("前一批旁路已退出，记忆整理队列已恢复。")
        .await;
    let failed = original_log.kind("aside_failed").await;
    assert_eq!(
        wire(&failed, &fixture()["events"][5]),
        fixture()["events"][5]
    );
    let next = next_call(&mut calls).await;
    assert_eq!(next.request.session_id.as_deref(), Some("other"));
    next.reply.send(frames("[]", "stop")).ok().unwrap();
    drop(interrupt);
    first.close().await;
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"empty\"} 1",
    )
    .await;
    assert_eq!(original_log.count("aside_done"), 0);
    assert_eq!(
        worker.service.metrics().aside_finished()[2],
        ("cancelled", 1)
    );
    assert_eq!(
        memory
            .port
            .query(Document::new(), &CancellationToken::new())
            .await
            .unwrap()["items"],
        json!([])
    );
    worker.finish().await;
    memory.shutdown.shutdown().await.unwrap();
    env.store.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn deadline_warns_then_shutdown_joins_a_provider_that_settles_late() {
    let env = Env::new(config(json!(IDLE.as_secs_f64()), String::new())).await;
    let (memory, mut worker, mut calls) =
        script_worker(&env, env.store.memory_db.clone(), IDLE * 4).await;
    let (files, _) = env.file(SID).await;
    let log = Arc::new(EventLog::default());
    let file = worker.session(SID, &files, &log);
    turn(&file, 6);
    let late = next_call(&mut calls).await;
    let warning = log.notice("记忆整理超时，未保存记录。").await;
    assert_eq!(log.count("aside_failed"), 0);
    assert_eq!(
        worker.service.metrics().aside_finished()[2],
        ("cancelled", 0)
    );
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"timeout\"} 1",
    )
    .await;
    assert!(file.has_active());
    worker.stop.cancel();
    assert!(timeout(IDLE, &mut worker.worker).await.is_err());
    late.reply
        .send(frames(fixture()["response"].as_str().unwrap(), "stop"))
        .ok()
        .unwrap();
    let failed = log.kind("aside_failed").await;
    assert_eq!(warning.request_id, failed.request_id);
    assert_eq!(failed.fields["message"], "interrupted");
    assert_eq!(
        worker.service.metrics().aside_finished()[2],
        ("cancelled", 1)
    );
    worker.finish().await;
    assert!(!file.has_active());
    assert_eq!(log.count("aside_done"), 0);
    assert_eq!(
        memory
            .port
            .query(Document::new(), &CancellationToken::new())
            .await
            .unwrap()["items"],
        json!([])
    );
    memory.shutdown.shutdown().await.unwrap();
    env.store.shutdown.shutdown().await.unwrap();
}

#[derive(Default)]
struct Actions(Mutex<std::collections::VecDeque<DbAction>>);

enum DbAction {
    Fail(ErrorKind),
    Unconfirmed,
    Hold {
        arrived: oneshot::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    },
}

struct ControlledDb {
    real: Arc<dyn Database>,
    actions: Arc<Actions>,
}

#[async_trait]
impl Database for ControlledDb {
    async fn execute(&self, job: SqliteJob, token: &CancellationToken) -> Result<()> {
        let action = self.actions.0.lock().unwrap().pop_front();
        match action {
            Some(DbAction::Fail(kind)) => Err(GatewayError::new(kind, "test database failure")),
            Some(DbAction::Unconfirmed) => {
                self.real.execute(job, token).await?;
                Err(GatewayError::new(
                    ErrorKind::WriteUncertain,
                    "test lost commit acknowledgement",
                ))
            }
            Some(DbAction::Hold { arrived, release }) => {
                self.real
                    .execute(
                        Box::new(move |conn| {
                            let result = job(conn);
                            arrived.send(()).unwrap();
                            release.recv_timeout(WAIT).unwrap();
                            result
                        }),
                        token,
                    )
                    .await
            }
            None => self.real.execute(job, token).await,
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn slow_commits_settle_after_interrupt_without_stalling_another_session() {
    let env = Env::new(config(json!(IDLE.as_secs_f64()), String::new())).await;
    let actions = Arc::new(Actions::default());
    let storage = Arc::new(ControlledDb {
        real: env.store.memory_db.clone(),
        actions: actions.clone(),
    });
    let (memory, worker, mut calls) = script_worker_with(
        &env,
        storage,
        provider::cache_ledger(env.store.db.clone()),
        WAIT,
        IDLE * 3,
    )
    .await;
    let cancel = CancellationToken::new();
    memory.port.query(Document::new(), &cancel).await.unwrap();
    let (arrived, committed) = oneshot::channel();
    let (finish, release) = std::sync::mpsc::channel();
    actions
        .0
        .lock()
        .unwrap()
        .push_back(DbAction::Hold { arrived, release });
    let log = Arc::new(EventLog::default());
    let (files, _) = env.file(SID).await;
    let dreamer = worker.session(SID, &files, &log);
    turn(&dreamer, 6);
    next_call(&mut calls)
        .await
        .reply
        .send(frames(fixture()["response"].as_str().unwrap(), "stop"))
        .ok()
        .unwrap();
    timeout(WAIT, committed).await.unwrap().unwrap();
    let other_log = Arc::new(EventLog::default());
    let waiting = worker.session("queued", &files, &other_log);
    turn(&waiting, 6);
    let rewind = dreamer.begin_rewind().unwrap();
    let interrupt = dreamer.interrupting();
    assert!(dreamer.has_active());
    let t0 = Instant::now();
    let (_, history) = env.file("independent").await;
    history
        .append(
            vec![doc(json!({"role":"user","content":"unblocked"}))],
            &cancel,
        )
        .await
        .unwrap();
    let rows: Vec<_> = history
        .records(cancel.clone())
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(rows[0].as_ref().unwrap()["content"], "unblocked");
    sleep(IDLE).await;
    println!(
        "Independent session append/read and Tokio timer during stopped Memory acknowledgement: {:?}",
        t0.elapsed()
    );
    assert!(dreamer.has_active());
    log.notice("记忆整理保存等待超时，提交结果尚未确认。").await;
    other_log
        .notice("记忆整理队列已暂停，正在等待前一批保存结果。")
        .await;
    assert!(metrics(&worker.service).contains("wing_dream_notes_total{outcome=\"inserted\"} 0"));
    assert!(timeout(IDLE, rewind.drain_writes()).await.is_err());
    no_call(&mut calls, IDLE).await;
    finish.send(()).unwrap();
    rewind.drain_writes().await;
    rewind.commit();
    dreamer.close().await;
    other_log
        .notice("前一批保存已结算，记忆整理队列已恢复。")
        .await;
    next_call(&mut calls)
        .await
        .reply
        .send(frames("[]", "stop"))
        .ok()
        .unwrap();
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"cancelled\"} 1",
    )
    .await;
    assert!(metrics(&worker.service).contains("wing_dream_notes_total{outcome=\"inserted\"} 1"));
    assert!(metrics(&worker.service).contains("wing_dream_notes_total{outcome=\"skipped\"} 1"));
    let documents = memory.port.query(Document::new(), &cancel).await.unwrap();
    assert_eq!(documents["items"].as_array().unwrap().len(), 1);
    assert_eq!(documents["items"][0]["summary"], "zeolite policy");
    drop(interrupt);
    worker.finish().await;
    memory.shutdown.shutdown().await.unwrap();
    env.store.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn write_outcomes_account_for_partial_failure_and_unconfirmed_durability() {
    let env = Env::new(config(json!(IDLE.as_secs_f64()), String::new())).await;
    let actions = Arc::new(Actions::default());
    let storage = Arc::new(ControlledDb {
        real: env.store.memory_db.clone(),
        actions: actions.clone(),
    });
    let (memory, worker, mut calls) = script_worker(&env, storage, WAIT).await;
    let cancel = CancellationToken::new();
    memory.port.query(Document::new(), &cancel).await.unwrap();
    let log = Arc::new(EventLog::default());
    let (files, _) = env.file(SID).await;
    let dreamer = worker.session(SID, &files, &log);
    let base = fixture();
    let answer = base["response"].as_str().unwrap();
    for (failures, outcome) in [
        (vec![DbAction::Fail(ErrorKind::Unavailable)], "partial"),
        (
            vec![
                DbAction::Fail(ErrorKind::Overloaded),
                DbAction::Fail(ErrorKind::Unavailable),
            ],
            "write_error",
        ),
        (
            vec![
                DbAction::Unconfirmed,
                DbAction::Fail(ErrorKind::Unavailable),
            ],
            "unconfirmed",
        ),
    ] {
        actions.0.lock().unwrap().extend(failures);
        turn(&dreamer, 6);
        next_call(&mut calls)
            .await
            .reply
            .send(frames(answer, "stop"))
            .ok()
            .unwrap();
        wait_for_metric(
            &worker.service,
            &format!("wing_dream_finished_total{{outcome=\"{outcome}\"}} 1"),
        )
        .await;
    }
    log.notice("记忆整理已保存 1 条，1 条保存失败。").await;
    log.notice("记忆整理已保存 0 条，2 条保存失败。").await;
    log.notice("记忆整理已保存 0 条，1 条保存失败。1 条提交结果未确认。")
        .await;
    assert!(metrics(&worker.service).contains("wing_dream_notes_total{outcome=\"failed\"} 4"));
    assert!(metrics(&worker.service).contains("wing_dream_notes_total{outcome=\"unconfirmed\"} 1"));
    let documents = memory.port.query(Document::new(), &cancel).await.unwrap();
    assert_eq!(documents["items"].as_array().unwrap().len(), 2);
    worker.finish().await;
    memory.shutdown.shutdown().await.unwrap();
    env.store.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn unbounded_candidates_disabled_config_and_snapshot_failures_are_visible() {
    let env = Env::new(config(json!(IDLE.as_secs_f64()), String::new())).await;
    let (send, mut calls) = mpsc::unbounded_channel();
    let script = Arc::new(Script(send));
    let ledger = provider::cache_ledger(env.store.db.clone());
    let (memory, dream) = env.memory(env.store.memory_db.clone()).await;
    let disabled = DreamService::new(
        config(Value::Null, String::new()).as_ref(),
        dream,
        script.clone(),
        ledger.clone(),
    )
    .unwrap();
    let log = Arc::new(EventLog::default());
    assert!(
        disabled
            .session(SID.into(), true, log.clone(), || unreachable!())
            .is_none()
    );
    let text = metrics(&disabled);
    assert!(text.contains("wing_dream_started_total 0"));
    assert!(text.contains("wing_dream_finished_total{outcome=\"saved\"} 0"));
    assert!(text.contains("wing_dream_notes_total{outcome=\"unconfirmed\"} 0"));
    let (invalid_mem, capability) = env.memory(env.store.memory_db.clone()).await;
    let invalid = DreamService::new(
        config(json!(0), String::new()).as_ref(),
        capability,
        script.clone(),
        ledger.clone(),
    );
    assert_eq!(invalid.err().unwrap().kind, ErrorKind::InvalidInput);
    invalid_mem.shutdown.shutdown().await.unwrap();

    let (queued_memory, capability) = env.memory(env.store.memory_db.clone()).await;
    let queued = DreamService::new(
        env.config.as_ref(),
        capability,
        script.clone(),
        ledger.clone(),
    )
    .unwrap();
    let worker = Worker::start(queued.clone()).await;
    let (files, _) = env.file(SID).await;
    let first = worker.session(SID, &files, &log);
    turn(&first, 6);
    let blocked = next_call(&mut calls).await;
    let sessions: Vec<_> = (0..255)
        .map(|index| {
            let session = worker.session(&format!("session-{index}"), &files, &log);
            turn(&session, 6);
            session
        })
        .collect();
    let extra_log = Arc::new(EventLog::default());
    let extra = worker.session("extra-candidate", &files, &extra_log);
    turn(&extra, 6);
    assert!(sessions.iter().all(|session| !session.has_active()));
    drop(sessions);
    assert_eq!(
        worker
            .service
            .run(CancellationToken::new())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    let interrupt = first.interrupting();
    extra_log
        .notice("记忆整理队列已暂停，正在等待前一批旁路退出。")
        .await;
    assert!(blocked.cancel.is_cancelled());
    assert!(calls.try_recv().is_err());
    blocked.reply.send(frames("[]", "stop")).ok().unwrap();
    drop(interrupt);
    let admitted = next_call(&mut calls).await;
    assert_eq!(
        admitted.request.session_id.as_deref(),
        Some("extra-candidate")
    );
    admitted
        .reply
        .send(frames(
            r#"[{"summary":"Beyond the previous Dream queue","content":"Accepted candidate"}]"#,
            "stop",
        ))
        .ok()
        .unwrap();
    extra_log.notice("记忆整理已保存 1 条。").await;
    extra.close().await;
    let results = queued_memory
        .port
        .query(Document::new(), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        results["items"][0]["summary"],
        "Beyond the previous Dream queue"
    );
    assert!(metrics(&worker.service).contains("wing_dream_started_total 2\n"));
    worker.stop.cancel();
    worker.service.stop.cancelled().await;
    assert_eq!(
        worker
            .service
            .wait_started(&CancellationToken::new())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unavailable
    );
    assert!(
        worker
            .service
            .session(SID.into(), true, log.clone(), || unreachable!())
            .is_none()
    );
    worker.finish().await;
    queued_memory.shutdown.shutdown().await.unwrap();

    let (memory2, capability) = env.memory(env.store.memory_db.clone()).await;
    let service = DreamService::new(env.config.as_ref(), capability, script, ledger).unwrap();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert_eq!(
        service.wait_started(&cancelled).await.unwrap_err().kind,
        ErrorKind::Cancelled
    );
    let worker = Worker::start(service).await;
    let file = worker
        .service
        .session(SID.into(), true, log.clone(), || {
            Err(GatewayError::new(
                ErrorKind::Unavailable,
                "test snapshot failed",
            ))
        })
        .unwrap();
    log.reject_next.store(true, Ordering::Relaxed);
    turn(&file, 6);
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"generation_error\"} 1",
    )
    .await;
    assert_eq!(worker.service.metrics().aside_started(), 0);
    no_call(&mut calls, IDLE).await;
    turn(&file, 6);
    log.notice("记忆整理失败，未保存记录。").await;
    worker.finish().await;
    memory2.shutdown.shutdown().await.unwrap();
    memory.shutdown.shutdown().await.unwrap();
    env.store.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn queue_freezes_origin_and_model_at_admission_and_worker_surfaces_a_panicked_job() {
    let env = Env::new(config(json!(IDLE.as_secs_f64()), String::new())).await;
    let (memory, worker, mut calls) = script_worker(&env, env.store.memory_db.clone(), WAIT).await;
    let log = Arc::new(EventLog::default());
    let (files, _) = env.file(SID).await;
    let first = worker.session(SID, &files, &log);
    turn(&first, 6);
    let work = next_call(&mut calls).await;
    let current = Arc::new(Mutex::new("created"));
    let snapshot_model = current.clone();
    let files2 = files.clone();
    let second = worker
        .service
        .session("queued".into(), true, log.clone(), move || {
            let mut frozen = snapshot(files2.clone());
            let source = *snapshot_model.lock().unwrap();
            frozen.request.model.model_name = source.into();
            frozen.message_uuid = Some(source.into());
            frozen.workspace = None;
            frozen.cache_probe = false;
            Ok(frozen)
        })
        .unwrap();
    turn(&second, 6);
    no_call(&mut calls, IDLE * 2).await;
    *current.lock().unwrap() = "at-admission";
    work.reply.send(frames("[]", "stop")).ok().unwrap();
    let call = next_call(&mut calls).await;
    assert_eq!(call.request.model.model_name, "at-admission");
    *current.lock().unwrap() = "after-admission";
    call.reply
        .send(frames(fixture()["response"].as_str().unwrap(), "stop"))
        .ok()
        .unwrap();
    log.notice("记忆整理已保存 2 条。").await;
    let found = memory
        .port
        .query(
            doc(json!({"text":"zeolite policy"})),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(found["items"][0]["session_id"], "queued");
    assert_eq!(found["items"][0]["model_name"], "at-admission");
    assert_eq!(found["items"][0]["message_uuid"], "at-admission");
    assert!(found["items"][0].get("workspace").is_none());

    let no_source = worker
        .service
        .session("missing".into(), true, log.clone(), move || {
            let mut request = snapshot(files.clone());
            request.message_uuid = None;
            Ok(request)
        })
        .unwrap();
    turn(&no_source, 6);
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"generation_error\"} 1",
    )
    .await;
    assert_eq!(worker.service.metrics().aside_started(), 2);

    let broken = worker
        .service
        .session("panics".into(), true, log, || panic!("test snapshot panic"))
        .unwrap();
    turn(&broken, 6);
    let error = timeout(WAIT, worker.worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Internal);
    broken.close().await;
    assert!(!broken.has_active());
    memory.shutdown.shutdown().await.unwrap();
    env.store.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn leased_dream_saves_actual_model_after_pre_generation_http_retry() {
    let (url, mut requests, http_stop, server) = start_endpoints(
        fixture()["response"].as_str().unwrap().into(),
        Some(FirstReply::Complete(
            StatusCode::SERVICE_UNAVAILABLE,
            String::new(),
        )),
    )
    .await;
    let env = Env::new(config_options(
        json!(IDLE.as_secs_f64()),
        url,
        json!({"max_retries": 1, "max_retry_delay": 0, "timeout_first_chunk": 2}),
    ))
    .await;
    let provider = provider::new(env.config.clone()).unwrap();
    let (memory, dream) = env.memory(env.store.memory_db.clone()).await;
    let ledger = provider::cache_ledger(env.store.db.clone());
    let worker = Worker::start(
        DreamService::new(env.config.as_ref(), dream, provider.port.clone(), ledger).unwrap(),
    )
    .await;
    let (files, _) = env.file(SID).await;
    let events = Arc::new(EventLog::default());
    let session = worker
        .service
        .session(SID.into(), true, events.clone(), move || {
            let mut captured = snapshot(files.clone());
            captured.request.model.model_id = Some("dream-alias".into());
            Ok(captured)
        })
        .unwrap();
    turn(&session, 6);
    let first = timeout(WAIT, requests.recv()).await.unwrap().unwrap();
    let second = timeout(WAIT, requests.recv()).await.unwrap().unwrap();
    assert_eq!(first, second);
    assert_eq!(second["model"], "accepted/dream");
    let done = events.kind("aside_done").await;
    assert_eq!(done.fields["model"], "accepted/dream");
    assert_eq!(done.fields["stop_reason"], "stop");
    events.notice("记忆整理已保存 2 条。").await;
    let found = memory
        .port
        .query(
            doc(json!({"text":"zeolite policy"})),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(found["items"][0]["model_name"], "accepted/dream");
    assert_eq!(found["items"][0]["message_uuid"], "final-assistant");
    worker.finish().await;
    provider.shutdown.shutdown().await.unwrap();
    memory.shutdown.shutdown().await.unwrap();
    env.store.shutdown.shutdown().await.unwrap();
    http_stop.cancel();
    timeout(WAIT, server).await.unwrap().unwrap().unwrap();
}

enum ObservedFrame {
    Tool(ToolDelta),
    Retry(FailureClass),
}

struct ObservingProvider(Arc<dyn ModelProvider>, mpsc::UnboundedSender<ObservedFrame>);
struct ObservingLease(Arc<dyn ModelLease>, mpsc::UnboundedSender<ObservedFrame>);

#[async_trait]
impl ModelProvider for ObservingProvider {
    async fn prepare_model(
        self: Arc<Self>,
        installed: &ModelBinding,
        cancel: &CancellationToken,
    ) -> Result<Arc<dyn ModelLease>> {
        let lease = self.0.clone().prepare_model(installed, cancel).await?;
        Ok(Arc::new(ObservingLease(lease, self.1.clone())))
    }

    async fn generate(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelCall> {
        self.0.generate(request, cancel).await
    }
}

#[async_trait]
impl ModelLease for ObservingLease {
    fn model(&self) -> &ModelBinding {
        self.0.model()
    }

    async fn generate_observed(
        &self,
        request: ModelRequest,
        request_id: Option<String>,
        cancel: CancellationToken,
    ) -> Result<ProviderCall> {
        let mut call = self
            .0
            .generate_observed(request, request_id, cancel)
            .await?;
        let observer = self.1.clone();
        call.frames = Box::pin(call.frames.inspect(move |frame| {
            let observation = match frame {
                Ok(ProviderFrame::Model(ModelFrame::ToolDelta(delta))) => {
                    ObservedFrame::Tool(delta.clone())
                }
                Ok(ProviderFrame::Retry(delivery)) => ObservedFrame::Retry(delivery.notice.class),
                _ => return,
            };
            observer.send(observation).unwrap();
        }));
        Ok(call)
    }
}

#[tokio::test]
async fn real_sse_retry_keeps_tool_attempt_even_when_final_answer_is_plain_text() {
    let attempted = json!({"id":"first","model":MODEL,"choices":[{"index":0,"delta":{"tool_calls":[
        {"index":0,"id":"call-1","type":"function","function":{"name":"Read","arguments":"{"}}
    ]}}]});
    let (truncate, after_delta) = oneshot::channel();
    let prefix = format!("data: {attempted}\n\n");
    let response = fixture()["response"].as_str().unwrap().to_owned();
    let (url, mut requests, http_stop, server) = start_endpoints(
        response.clone(),
        Some(FirstReply::Truncate {
            prefix,
            after_delta,
        }),
    )
    .await;
    let env = Env::new(config_options(
        json!(IDLE.as_secs_f64()),
        url,
        json!({
            "max_retries": 1, "max_retry_delay": 0, "timeout_first_chunk": 2,
        }),
    ))
    .await;
    let provider = provider::new(env.config.clone()).unwrap();
    let (memory, dream) = env.memory(env.store.memory_db.clone()).await;
    let ledger = provider::cache_ledger(env.store.db.clone());
    let (observed, mut observations) = mpsc::unbounded_channel();
    let tapped = Arc::new(ObservingProvider(provider.port.clone(), observed));
    let worker =
        Worker::start(DreamService::new(env.config.as_ref(), dream, tapped, ledger).unwrap()).await;
    let (files, _) = env.file(SID).await;
    let events = Arc::new(EventLog::default());
    let session = worker.session(SID, &files, &events);
    turn(&session, 6);
    let first = timeout(WAIT, requests.recv()).await.unwrap().unwrap();
    let Some(ObservedFrame::Tool(delta)) = timeout(WAIT, observations.recv()).await.unwrap() else {
        panic!("expected a real tool delta before the truncated body");
    };
    assert_eq!(
        (
            delta.id.as_str(),
            delta.name.as_str(),
            delta.args_fragment.as_str()
        ),
        ("call-1", "Read", "{")
    );
    assert!(!delta.is_final);
    assert!(requests.try_recv().is_err());
    truncate.send(()).unwrap();
    assert!(matches!(
        timeout(WAIT, observations.recv()).await.unwrap(),
        Some(ObservedFrame::Retry(FailureClass::Connect))
    ));
    let second = timeout(WAIT, requests.recv()).await.unwrap().unwrap();
    assert_eq!(first, second);
    assert_eq!(
        events.kind("aside_done").await.fields["tools_ignored"],
        json!([])
    );
    let done = events.kind("aside_done").await;
    assert_eq!(done.fields["content"], response);
    assert_eq!(done.fields["stop_reason"], "stop");
    events.notice("记忆整理失败，未保存记录。").await;
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"invalid\"} 1",
    )
    .await;
    assert_eq!(events.count("aside_done"), 1);
    assert_eq!(events.count("aside_failed"), 0);
    assert_eq!(
        memory
            .port
            .query(Document::new(), &CancellationToken::new())
            .await
            .unwrap()["items"],
        json!([])
    );
    worker.finish().await;
    assert!(requests.try_recv().is_err());
    provider.shutdown.shutdown().await.unwrap();
    memory.shutdown.shutdown().await.unwrap();
    env.store.shutdown.shutdown().await.unwrap();
    http_stop.cancel();
    timeout(WAIT, server).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn real_dream_distinguishes_clean_eof_and_verified_retries_from_tool_or_invalid_wire() {
    let response = fixture()["response"].as_str().unwrap().to_owned();
    let openai_text = |text: &str| {
        let body = json!({"choices":[{"index":0,"delta":{"content":text}}]});
        format!("data: {body}\n\n")
    };
    let stop = "data: {\"choices\":[{\"index\":0,\"finish_reason\":\"stop\"}]}\n\n";
    let data_error = "data: {\"error\":{\"type\":\"overloaded_error\"}}\n\n";
    let openai_eof =
        |error: &str| openai_text(&response[..1]) + error + &openai_text(&response[1..]) + stop;
    let anth_error = anthropic_event(
        "error",
        json!({"type":"error","error":{"type":"overloaded_error"}}),
    );
    let confirmed = anthropic_event(
        "content_block_start",
        json!({"type":"content_block_start","index":0,
        "content_block":{"type":"tool_use","id":"call-r8","name":"Read","input":{"path":"fixture"}}}),
    ) + &anthropic_event(
        "content_block_stop",
        json!({"type":"content_block_stop","index":0}),
    );
    let opaque = anthropic_event(
        "content_block_start",
        json!({"type":"content_block_start","index":0,
        "content_block":{"type":"server_tool_use","id":"srvtoolu_fixture","name":"web_search","input":{}}}),
    );
    let cases = [
        (
            "openai-data-error-eof",
            ProviderProtocol::OpenAi,
            openai_eof(data_error),
            1,
            true,
        ),
        (
            "openai-named-error-eof",
            ProviderProtocol::OpenAi,
            openai_eof(&format!("event: error\n{data_error}")),
            1,
            true,
        ),
        (
            "openai-malformed-error",
            ProviderProtocol::OpenAi,
            "event: error\ndata: {\n\n".into(),
            2,
            false,
        ),
        (
            "openai-malformed-data-eof",
            ProviderProtocol::OpenAi,
            openai_eof("data: {\n\n"),
            1,
            false,
        ),
        (
            "anthropic-verified-error",
            ProviderProtocol::Anthropic,
            anthropic_start() + &anth_error,
            2,
            true,
        ),
        (
            "anthropic-confirmed-tool-retry",
            ProviderProtocol::Anthropic,
            anthropic_start() + &confirmed + &anth_error,
            2,
            false,
        ),
        (
            "anthropic-opaque-tool-retry",
            ProviderProtocol::Anthropic,
            anthropic_start() + &opaque + &anth_error,
            2,
            false,
        ),
    ];
    for (case, protocol, first, attempts, save) in cases {
        let (url, mut requests, http_stop, server) = start_endpoints(
            response.clone(),
            Some(FirstReply::Complete(StatusCode::OK, first)),
        )
        .await;
        let url = if protocol == ProviderProtocol::Anthropic {
            url.strip_suffix("/v1").unwrap().to_owned()
        } else {
            url
        };
        let env = Env::new(protocol_config(
            json!(IDLE.as_secs_f64()),
            url,
            json!({"max_retries":1,"max_retry_delay":0,"timeout_first_chunk":2}),
            protocol,
        ))
        .await;
        let provider = provider::new(env.config.clone()).unwrap();
        let (memory, dream) = env.memory(env.store.memory_db.clone()).await;
        let (observed, mut observations) = mpsc::unbounded_channel();
        let tapped = Arc::new(ObservingProvider(provider.port.clone(), observed));
        let worker = Worker::start(
            DreamService::new(
                env.config.as_ref(),
                dream,
                tapped,
                provider::cache_ledger(env.store.db.clone()),
            )
            .unwrap(),
        )
        .await;
        let (files, _) = env.file(SID).await;
        let events = Arc::new(EventLog::default());
        let session = worker.session(SID, &files, &events);
        turn(&session, 6);
        let first = timeout(WAIT, requests.recv()).await.unwrap().unwrap();
        if attempts == 2 {
            assert_eq!(
                first,
                timeout(WAIT, requests.recv()).await.unwrap().unwrap(),
                "{case}"
            );
        }
        let done = events.kind("aside_done").await;
        assert_eq!(done.fields["content"], response, "{case}");
        let reason = if protocol == ProviderProtocol::OpenAi {
            "stop"
        } else {
            "end_turn"
        };
        assert_eq!(done.fields["stop_reason"], reason, "{case}");
        assert_eq!(done.fields["tools_ignored"], json!([]), "{case}");
        let (notice, outcome) = if save {
            ("记忆整理已保存 2 条。", "saved")
        } else {
            ("记忆整理失败，未保存记录。", "invalid")
        };
        events.notice(notice).await;
        wait_for_metric(
            &worker.service,
            &format!("wing_dream_finished_total{{outcome=\"{outcome}\"}} 1"),
        )
        .await;
        let found = memory
            .port
            .query(Document::new(), &CancellationToken::new())
            .await
            .unwrap();
        let items = found["items"].as_array().unwrap();
        assert_eq!(items.len(), if save { 2 } else { 0 }, "{case}");
        if save {
            let mut texts = Vec::new();
            for note in items {
                let detail = memory
                    .port
                    .query(doc(json!({"id": note["id"]})), &CancellationToken::new())
                    .await
                    .unwrap();
                assert_eq!(detail["model_name"], MODEL, "{case}");
                assert_eq!(detail["message_uuid"], "final-assistant", "{case}");
                texts.push((
                    detail["summary"].as_str().unwrap().to_owned(),
                    detail["content"].as_str().unwrap().to_owned(),
                ));
            }
            texts.sort_unstable();
            assert_eq!(
                texts,
                [
                    ("opal setup".into(), "Instructions for opal setup".into()),
                    (
                        "zeolite policy".into(),
                        "Instructions for zeolite policy".into()
                    )
                ],
                "{case}"
            );
        }
        worker.finish().await;
        assert_eq!(events.count("aside_done"), 1, "{case}");
        assert_eq!(events.count("aside_failed"), 0, "{case}");
        assert!(requests.try_recv().is_err(), "{case}");
        let mut retries = 0;
        let mut final_tools = 0;
        while let Ok(frame) = observations.try_recv() {
            match frame {
                ObservedFrame::Retry(class) => {
                    assert_eq!(class, FailureClass::StreamError, "{case}");
                    retries += 1;
                }
                ObservedFrame::Tool(delta) => {
                    assert_eq!(delta.id, "call-r8", "{case}");
                    assert!(delta.is_final, "{case}");
                    final_tools += 1;
                }
            }
        }
        assert_eq!(retries, attempts - 1, "{case}");
        assert_eq!(
            final_tools,
            usize::from(case == "anthropic-confirmed-tool-retry"),
            "{case}"
        );
        provider.shutdown.shutdown().await.unwrap();
        memory.shutdown.shutdown().await.unwrap();
        env.store.shutdown.shutdown().await.unwrap();
        http_stop.cancel();
        timeout(WAIT, server).await.unwrap().unwrap().unwrap();
    }
}

#[tokio::test]
async fn cancellation_and_deadline_keep_answers_acquired_before_slow_cache_ack() {
    for interrupt in [true, false] {
        let env = Env::new(config(json!(IDLE.as_secs_f64()), String::new())).await;
        let actions = Arc::new(Actions::default());
        let ledger_db = Arc::new(ControlledDb {
            real: env.store.db.clone(),
            actions: actions.clone(),
        });
        let (arrived, committed) = oneshot::channel();
        let (finish, release) = std::sync::mpsc::channel();
        actions
            .0
            .lock()
            .unwrap()
            .push_back(DbAction::Hold { arrived, release });
        let ledger = provider::cache_ledger(ledger_db);
        let deadline = if interrupt { WAIT } else { IDLE * 6 };
        let (memory, mut worker, mut calls) = script_worker_with(
            &env,
            env.store.memory_db.clone(),
            ledger,
            deadline,
            WRITE_OBSERVE,
        )
        .await;
        let (files, _) = env.file(SID).await;
        let sessions = Arc::new(EventLog::default());
        let first = worker.session(SID, &files, &sessions);
        let second_log = Arc::new(EventLog::default());
        let second = worker.session("queued", &files, &second_log);
        turn(&first, 6);
        let mut reply = frames(fixture()["response"].as_str().unwrap(), "stop");
        let Ok(ModelFrame::Completed { cache_parts, .. }) = &mut reply[1] else {
            unreachable!()
        };
        cache_parts.push(CachePart {
            label: "system:wire".into(),
            sha: "anchor".into(),
            chars: 5,
            source: None,
        });
        next_call(&mut calls).await.reply.send(reply).ok().unwrap();
        timeout(WAIT, committed).await.unwrap().unwrap();
        turn(&second, 6);
        let guard = interrupt.then(|| first.interrupting());
        let answer = sessions.kind("aside_done").await;
        assert!(!answer.fields.contains_key("cache_expected_tokens"));
        assert_eq!(answer.fields["cache_verdict"], "");
        assert_eq!(sessions.count("aside_failed"), 0);
        let outcome = if interrupt { "cancelled" } else { "timeout" };
        wait_for_metric(
            &worker.service,
            &format!("wing_dream_finished_total{{outcome=\"{outcome}\"}} 1"),
        )
        .await;
        let next = next_call(&mut calls).await;
        assert_eq!(next.request.session_id.as_deref(), Some("queued"));
        assert_eq!(second_log.count("notice"), 0);
        next.reply.send(frames("[]", "stop")).ok().unwrap();
        second_log.kind("aside_done").await;
        assert_eq!(worker.service.metrics().aside_finished()[0], ("success", 2));
        assert_eq!(
            memory
                .port
                .query(Document::new(), &CancellationToken::new())
                .await
                .unwrap()["items"],
            json!([])
        );
        drop(guard);
        worker.stop.cancel();
        assert!(timeout(IDLE, &mut worker.worker).await.is_err());
        finish.send(()).unwrap();
        worker.finish().await;
        memory.shutdown.shutdown().await.unwrap();
        env.store.shutdown.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn detached_cache_observations_do_not_discard_later_dream_cache_evidence() {
    use tokio::sync::Semaphore;

    struct HeldLedger {
        entered: mpsc::UnboundedSender<String>,
        release: Semaphore,
        real: Arc<dyn CacheLedger>,
    }

    #[async_trait]
    impl CacheLedger for HeldLedger {
        async fn record(
            &self,
            observation: CacheObservation,
            cancel: &CancellationToken,
        ) -> Result<Option<Document>> {
            self.entered.send(observation.session_id.clone()).unwrap();
            self.release.acquire().await.unwrap().forget();
            self.real.record(observation, cancel).await
        }

        async fn report(
            &self,
            id: &str,
            limit: usize,
            cancel: &CancellationToken,
        ) -> Result<Document> {
            self.real.report(id, limit, cancel).await
        }

        async fn clear(&self, id: &str, cancel: &CancellationToken) -> Result<()> {
            self.real.clear(id, cancel).await
        }
    }

    let env = Env::new(config(json!(IDLE.as_secs_f64()), String::new())).await;
    let (entered, mut received) = mpsc::unbounded_channel();
    let ledger = Arc::new(HeldLedger {
        entered,
        release: Semaphore::new(0),
        real: provider::cache_ledger(env.store.db.clone()),
    });
    let (memory, worker, mut calls) = script_worker_with(
        &env,
        env.store.memory_db.clone(),
        ledger.clone(),
        WAIT,
        WRITE_OBSERVE,
    )
    .await;
    let (files, _) = env.file(SID).await;
    for index in 0..9 {
        let id = format!("cache-{index}");
        let events = Arc::new(EventLog::default());
        let session = worker.session(&id, &files, &events);
        let part = CachePart {
            label: "system:wire".into(),
            sha: "anchor".into(),
            chars: 5,
            source: None,
        };
        if index == 8 {
            ledger
                .real
                .record(
                    CacheObservation {
                        session_id: id.clone(),
                        parts: vec![part.clone()],
                        purpose: "main".into(),
                        model: MODEL.into(),
                        provider: "dream-test".into(),
                        prompt_tokens: 18,
                        cached_tokens: 0,
                        advance_head: true,
                    },
                    &CancellationToken::new(),
                )
                .await
                .unwrap()
                .unwrap();
        }
        turn(&session, 6);
        let mut reply = frames("[]", "stop");
        let Ok(ModelFrame::Completed { cache_parts, .. }) = &mut reply[1] else {
            unreachable!()
        };
        cache_parts.push(part);
        next_call(&mut calls).await.reply.send(reply).ok().unwrap();
        assert_eq!(timeout(WAIT, received.recv()).await.unwrap().unwrap(), id);
        if index < 8 {
            let _interrupt = session.interrupting();
            assert_eq!(events.kind("aside_done").await.fields["cache_verdict"], "");
        } else {
            ledger.release.add_permits(9);
            let event = events.kind("aside_done").await;
            assert_eq!(event.fields["cache_verdict"], "block_granularity");
            assert_eq!(event.fields["cache_expected_tokens"], 18);
            let report = ledger
                .report(&id, 10, &CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(report["summary"]["calls"], 2);
        }
        session.close().await;
    }
    worker.finish().await;
    memory.shutdown.shutdown().await.unwrap();
    env.store.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn release_reservation_and_rewind_settle_against_dream_admission() {
    let env = Env::new(config(json!(IDLE.as_secs_f64()), String::new())).await;
    let (memory, worker, mut calls) = script_worker(&env, env.store.memory_db.clone(), WAIT).await;
    let (files, _) = env.file(SID).await;
    let events = Arc::new(EventLog::default());
    let session = worker.session(SID, &files, &events);
    let cancelled = CancellationToken::new();
    turn(&session, 6);
    let release = session.try_release().ok().unwrap();
    no_call(&mut calls, IDLE * 2).await;
    assert!(session.begin_rewind().is_err());
    drop(release);
    let active = next_call(&mut calls).await;
    assert!(session.try_release().is_err());
    let rewind = session.begin_rewind().ok().unwrap();
    rewind.drain_writes().await;
    active
        .reply
        .send(frames(fixture()["response"].as_str().unwrap(), "stop"))
        .ok()
        .unwrap();
    let ended = events.kind("aside_done").await;
    assert_eq!(
        memory
            .port
            .query(Document::new(), &cancelled)
            .await
            .unwrap()["items"],
        json!([])
    );
    rewind.commit();
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"cancelled\"} 1",
    )
    .await;
    assert_eq!(
        memory
            .port
            .query(Document::new(), &cancelled)
            .await
            .unwrap()["items"],
        json!([])
    );
    turn(&session, 5);
    no_call(&mut calls, IDLE * 2).await;
    turn(&session, 1);
    let active = next_call(&mut calls).await;
    let rewind = session.begin_rewind().ok().unwrap();
    rewind.drain_writes().await;
    active
        .reply
        .send(frames(fixture()["response"].as_str().unwrap(), "stop"))
        .ok()
        .unwrap();
    events
        .find(|event| event.kind == "aside_done" && event.request_id != ended.request_id)
        .await;
    assert_eq!(
        memory
            .port
            .query(Document::new(), &cancelled)
            .await
            .unwrap()["items"],
        json!([])
    );
    drop(rewind);
    events.notice("记忆整理已保存 2 条。").await;
    wait_for_metric(
        &worker.service,
        "wing_dream_finished_total{outcome=\"saved\"} 1",
    )
    .await;
    let released = worker.session("released", &files, &events);
    turn(&released, 6);
    released.try_release().ok().unwrap().commit();
    turn(&released, 6);
    no_call(&mut calls, IDLE * 2).await;
    let uncertain = worker.session("uncertain", &files, &events);
    turn(&uncertain, 6);
    uncertain.begin_rewind().ok().unwrap().fence();
    assert!(uncertain.begin_rewind().is_err());
    no_call(&mut calls, IDLE * 2).await;
    worker.finish().await;
    memory.shutdown.shutdown().await.unwrap();
    env.store.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn assembled_services_share_live_memory_metrics_and_real_storage() {
    use crate::boundary::Shutdown;
    use crate::boundary::services::{ServiceDependencies, WakeEvents};
    use crate::services::{
        ServiceAssembly, assemble, new_wake, open_memory_with_handle, open_service_storage, ops,
        ops::tests::{MaintenanceSessions, live},
        routes,
        tests::{Worker as Supervised, request, settled, subscribe, wire},
        wake::tests::{FileDb, Sessions, signal},
    };
    use axum::http::StatusCode;

    let base = fixture();
    let (url, mut requests, http_stop, server) =
        start_endpoints(base["response"].as_str().unwrap().into(), None).await;
    let mut settings = config(json!(IDLE.as_secs_f64()), url);
    Arc::get_mut(&mut Arc::get_mut(&mut settings).unwrap().0)
        .unwrap()
        .effective["memory"]["index_history"] = json!(true);
    let temp = tempfile::tempdir().unwrap();
    let paths = Paths {
        core: temp.path().join("core"),
        sessions: temp.path().join("sessions"),
    };
    let cancel = CancellationToken::new();
    let owned = open_service_storage(settings.clone(), paths.clone(), cancel.child_token())
        .await
        .unwrap();
    let memory = owned.memory();
    let storage = owned.storage();
    let entry = storage.file.claim(SID, &cancel).await.unwrap();
    let files = storage.file.files(&entry, &cancel).await.unwrap();
    install_trace_history(&paths).await;
    let provider = provider::new(settings.clone()).unwrap();
    let ledger = provider::cache_ledger(storage.db.clone());
    let read_port = FileDb::read_only(&paths.core.join("wing.db"));
    let ops = ops::Ops::new(
        settings.clone(),
        storage.db.clone(),
        read_port,
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    let wake = new_wake(settings.clone(), storage.db.clone()).unwrap();
    let sessions = Sessions::standard();
    let maintenance = Arc::new(MaintenanceSessions {
        evicted: Semaphore::new(0),
        archived: Semaphore::new(0),
        flushed: false.into(),
    });
    let dependencies = || ServiceDependencies {
        config: settings.clone(),
        database: storage.db.clone(),
        history: storage.history.clone(),
        provider: provider.port.clone(),
        wake_sessions: sessions.clone(),
        maintenance: maintenance.clone(),
        memory: memory.port.clone(),
    };
    let assembly = |ops| ServiceAssembly {
        storage: owned.clone(),
        cache: ledger.clone(),
        ops,
        metrics_source: live(),
        terminals: None,
    };
    let second_paths = Paths {
        core: temp.path().join("other-core"),
        sessions: temp.path().join("other-history"),
    };
    let second = storage::open(second_paths.clone(), cancel.child_token())
        .await
        .unwrap();
    let wrong_reads = FileDb::read_only(&second_paths.core.join("wing.db"));
    let wrong_ops = ops::Ops::new(
        settings.clone(),
        storage.db.clone(),
        wrong_reads,
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    assert_eq!(
        assemble(dependencies(), wake.clone(), assembly(wrong_ops))
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::InvalidInput
    );
    let mut wrong_history = dependencies();
    wrong_history.history = second.history.clone();
    assert_eq!(
        assemble(wrong_history, wake.clone(), assembly(ops.clone()))
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::InvalidInput
    );
    second.shutdown.shutdown().await.unwrap();
    let mut wrong = dependencies();
    let (other, _) = open_memory_with_handle(
        settings.clone(),
        storage.memory_db.clone(),
        storage.memory_reads.clone(),
    )
    .await
    .unwrap();
    wrong.memory = other.port;
    assert_eq!(
        assemble(wrong, wake.clone(), assembly(ops.clone()))
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::InvalidInput
    );
    other.shutdown.shutdown().await.unwrap();
    let prepared = assembly(ops.clone())
        .prepare(provider.port.clone())
        .await
        .unwrap();
    let dream = prepared.dream().clone();
    let services = prepared.attach(dependencies(), wake.clone()).unwrap();
    assert!(Arc::ptr_eq(
        services.memory_workers().unwrap().dream(),
        &dream
    ));
    assert_eq!(
        assemble(dependencies(), wake.clone(), assembly(ops.clone()))
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Conflict
    );
    let bound = services.operational().unwrap();
    assert!(Arc::ptr_eq(&ops, &bound.ops));
    let app = routes(services.clone());
    let wake_worker = Supervised::start(wake.clone());
    let audit_worker = Supervised::start(ops.audit.clone());
    let cancel = CancellationToken::new();
    let without_memory = timeout(Duration::from_millis(30), services.wait_ready(&cancel)).await;
    assert!(without_memory.is_err());
    let stop = CancellationToken::new();
    let memory_worker = tokio::spawn({
        let services = services.clone();
        let stop = stop.clone();
        async move { services.memory_workers().unwrap().run(stop).await }
    });
    timeout(WAIT, services.wait_ready(&cancel))
        .await
        .unwrap()
        .unwrap();
    let workers = services.memory_workers().unwrap();
    assert_eq!(
        workers
            .run(CancellationToken::new())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    let maintenance = Supervised::start(bound.maintenance.clone());
    let log = Arc::new(EventLog::default());
    let session = workers
        .dream()
        .session(SID.into(), true, log.clone(), move || {
            Ok(snapshot(files.clone()))
        })
        .unwrap();
    turn(&session, 6);
    let dream = timeout(WAIT, requests.recv()).await.unwrap().unwrap();
    assert_eq!(dream["model"], MODEL);
    log.notice("记忆整理已保存 2 条。").await;
    let trace = workers.trace().unwrap();
    timeout(WAIT, async {
        while trace.metrics().lagging || trace.metrics().model_total == 0 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    let explicit = wire(
        &app,
        "POST",
        "/api/memory",
        Some(json!({
            "summary":"Explicit assembly note", "content":"copy this across restarts"
        })),
        StatusCode::CREATED,
    )
    .await;
    let id = explicit["id"].as_i64().unwrap();
    let detail = memory
        .port
        .query(doc(json!({"id":id})), &cancel)
        .await
        .unwrap();
    assert_eq!(detail["content"], "copy this across restarts");
    let list = wire(
        &app,
        "POST",
        "/api/memory/list",
        Some(json!({"sources":["dream"],"limit":1})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["next_offset"], 1);
    let trace_hit = wire(
        &app,
        "POST",
        "/api/memory/search",
        Some(json!({"sources":["trace"],"text":"iolite"})),
        StatusCode::OK,
    )
    .await;
    let trace_items = trace_hit["items"].as_array().unwrap();
    assert_eq!(trace_items.len(), 1);
    let trace_id = trace_items[0]["id"].as_i64().unwrap();
    let page = wire(
        &app,
        "GET",
        &format!("/api/memory/{trace_id}"),
        None,
        StatusCode::OK,
    )
    .await;
    assert_eq!(page["content"], "Assistant\nAnswer iolite and emerald");
    wire(
        &app,
        "GET",
        "/api/memory/9223372036854775807",
        None,
        StatusCode::NOT_FOUND,
    )
    .await;
    let canceled = CancellationToken::new();
    canceled.cancel();
    assert_eq!(
        memory
            .port
            .query(doc(json!({"id":id})), &canceled)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );

    let wake_id = subscribe(&app).await;
    wake.accept(signal("done", "source"), &cancel)
        .await
        .unwrap();
    assert_eq!(settled(&app, wake_id).await["fire_count"], 1);
    let failed_id = subscribe(&app).await;
    wake.report_rejected_ask("source").unwrap();
    assert_eq!(settled(&app, failed_id).await["state"], "failed");
    ops.metrics.aside_started("btw");
    ops.metrics.aside_finished("btw", "success");
    let (status, metrics) = request(&app, "GET", "/metrics", None).await;
    assert_eq!(status, StatusCode::OK);
    for sample in [
        "wing_memory_hits_total{source=\"dream\"} 1",
        "wing_memory_hits_total{source=\"trace\"} 1",
        "wing_memory_hits_total{source=\"explicit\"} 0",
        "wing_memory_reads_total{source=\"explicit\"} 1",
        "wing_memory_reads_total{source=\"dream\"} 0",
        "wing_memory_reads_total{source=\"trace\"} 1",
        "wing_aside_started_total{purpose=\"dream\"} 1",
        "wing_aside_finished_total{purpose=\"dream\",outcome=\"success\"} 1",
        "wing_aside_finished_total{purpose=\"btw\",outcome=\"success\"} 1",
        "wing_aside_started_total{purpose=\"other\"} 0",
        "wing_dream_notes_total{outcome=\"inserted\"} 2",
        "wing_wake_deliveries_total{kind=\"session\",outcome=\"delivered\"} 1",
        "wing_wake_deliveries_total{kind=\"session\",outcome=\"failed\"} 0",
        "wing_errors_total{component=\"wake\",kind=\"dispatch_failed\"} 1",
    ] {
        assert_eq!(
            metrics.lines().filter(|line| *line == sample).count(),
            1,
            "{sample}"
        );
    }
    for (field, ratio) in trace.metrics().attribution_ratios() {
        let expected = format!(
            "wing_memory_trace_attribution_ratio{{field=\"{field}\"}} {}",
            ratio.unwrap()
        );
        assert!(metrics.lines().any(|line| line == expected), "{expected}");
    }
    for family in [
        "wing_aside_started_total",
        "wing_aside_finished_total",
        "wing_dream_notes_total",
        "wing_memory_hits_total",
        "wing_memory_reads_total",
        "wing_memory_trace_attribution_ratio",
        "wing_wake_deliveries_total",
    ] {
        assert_eq!(
            metrics
                .lines()
                .filter(|line| line.starts_with(&format!("# TYPE {family} ")))
                .count(),
            1
        );
    }
    maintenance.stop().await;
    stop.cancel();
    timeout(WAIT, memory_worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    wake_worker.stop().await;
    ops.audit.shutdown().await.unwrap();
    audit_worker.join().await;
    provider.shutdown.shutdown().await.unwrap();
    memory.shutdown.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
    http_stop.cancel();
    server.await.unwrap().unwrap();

    let reopened = storage::open(paths, CancellationToken::new())
        .await
        .unwrap();
    let memory = open_memory_with_dream(
        settings,
        reopened.memory_db.clone(),
        reopened.memory_reads.clone(),
    )
    .await
    .unwrap()
    .0;
    let result = memory
        .port
        .query(doc(json!({"id":id})), &cancel)
        .await
        .unwrap();
    assert_eq!(result["content"], "copy this across restarts");
    assert_eq!(
        memory
            .port
            .query(doc(json!({"id":trace_id})), &cancel)
            .await
            .unwrap()["content"],
        "Assistant\nAnswer iolite and emerald"
    );
    memory.shutdown.shutdown().await.unwrap();
    reopened.shutdown.shutdown().await.unwrap();
}

async fn install_trace_history(paths: &Paths) {
    let history = include_bytes!("../memory/trace/fixtures/history.jsonl");
    let oracle = paths.sessions.join("oracle");
    tokio::fs::create_dir_all(&oracle).await.unwrap();
    tokio::fs::write(oracle.join("metadata.json"), "{}")
        .await
        .unwrap();
    tokio::fs::write(oracle.join("history.jsonl"), history)
        .await
        .unwrap();
}
