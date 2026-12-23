use std::{
    collections::{HashSet, VecDeque},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::stream;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;

use crate::boundary::{
    ResultStream,
    agent::{FeedbackAnswer, SteerBatch, TurnInbox},
    config::{
        AgentTemplate, ConfigSnapshot, ConfigSource, ModelBinding, ProviderConfig, ProviderProtocol,
    },
    event::{Audience, Event, EventSink},
    model::{ContentBlock, ModelContent},
    provider::{
        CacheLedger, CacheObservation, ModelCall, ModelFrame, ModelProgress, ModelProvider,
        ModelRequest, StreamSnapshot, ToolDelta,
    },
    storage::{FileRef, HistoryLog, MediaReader, MediaRef, SpillStore, SpillWriter},
    tools::{Ask, ToolEvent, ToolExecutor, ToolOutput, ToolRequest},
};

use super::*;

const SID: &str = "s2-store-roundtrip";

#[derive(Default)]
struct Bus {
    events: Mutex<Vec<Event>>,
    reject: Mutex<Option<&'static str>>,
    changed: Notify,
}

impl EventSink for Bus {
    fn publish(&self, _: Audience, event: Event) -> Result<()> {
        if self
            .reject
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|kind| *kind == event.kind)
        {
            return Err(GatewayError::new(ErrorKind::Lagged, "subscriber failed"));
        }
        self.events.lock().unwrap().push(event);
        self.changed.notify_one();
        Ok(())
    }
}

impl Bus {
    async fn wait_for(&self, kind: &str) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let changed = self.changed.notified();
                if self.kinds().contains(&kind.to_owned()) {
                    break;
                }
                changed.await;
            }
        })
        .await
        .unwrap();
    }
    fn kinds(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|event| event.kind.clone())
            .collect()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    Rollback,
    Uncertain,
}

struct Disk {
    path: PathBuf,
    fault: Mutex<Option<(&'static str, Fault)>>,
    batches: Mutex<Vec<Vec<String>>>,
}

impl Disk {
    async fn read(path: PathBuf) -> Result<Vec<Document>> {
        tokio::task::spawn_blocking(move || match std::fs::read_to_string(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(io_error(error)),
            Ok(content) => content
                .lines()
                .map(|line| {
                    serde_json::from_str(line)
                        .map_err(|error| GatewayError::new(ErrorKind::Internal, error.to_string()))
                })
                .collect(),
        })
        .await
        .unwrap()
    }
    async fn all(&self) -> Vec<Document> {
        Self::read(self.path.clone()).await.unwrap()
    }
}

#[async_trait]
impl HistoryLog for Disk {
    async fn records(&self, cancel: CancellationToken) -> Result<ResultStream<Document>> {
        check_cancel(&cancel)?;
        Ok(Box::pin(stream::iter(
            Self::read(self.path.clone()).await?.into_iter().map(Ok),
        )))
    }
    async fn append(&self, records: Vec<Document>, cancel: &CancellationToken) -> Result<()> {
        check_cancel(cancel)?;
        let kinds = records
            .iter()
            .map(|record| {
                record
                    .get("type")
                    .unwrap_or(&record["role"])
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect::<Vec<_>>();
        let fault = {
            let mut fault = self.fault.lock().unwrap();
            if fault.is_some_and(|(key, _)| {
                kinds.iter().any(|kind| kind == key)
                    || records
                        .iter()
                        .any(|r| r.get("origin_request_id").is_some_and(|id| id == key))
            }) {
                fault.take().map(|(_, fault)| fault)
            } else {
                None
            }
        };
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(io_error)?;
            let offset = file.metadata().map_err(io_error)?.len();
            for record in records {
                serde_json::to_writer(&mut file, &record).unwrap();
                file.write_all(b"\n").map_err(io_error)?;
            }
            file.sync_all().map_err(io_error)?;
            match fault {
                Some(Fault::Rollback) => {
                    file.set_len(offset).map_err(io_error)?;
                    file.sync_all().map_err(io_error)?;
                    Err(GatewayError::new(
                        ErrorKind::Internal,
                        "injected append rolled back on disk",
                    ))
                }
                Some(Fault::Uncertain) => Err(GatewayError::new(
                    ErrorKind::WriteUncertain,
                    "injected unknown commit acknowledgement",
                )),
                None => Ok(()),
            }
        })
        .await
        .unwrap()?;
        self.batches.lock().unwrap().push(kinds);
        Ok(())
    }
    async fn read_aux(&self, _: &str, _: &CancellationToken) -> Result<Option<Document>> {
        panic!("unused test aux port")
    }
    async fn write_aux(&self, _: &str, _: Document, _: &CancellationToken) -> Result<()> {
        panic!("unused test aux port")
    }
    async fn delete_aux(&self, _: &str, _: &CancellationToken) -> Result<()> {
        panic!("unused test aux port")
    }
    async fn seal(&self) -> Result<()> {
        panic!("session owns sealing")
    }
}

fn io_error(error: std::io::Error) -> GatewayError {
    GatewayError::new(ErrorKind::Internal, error.to_string())
}

struct Files(PathBuf);

#[async_trait]
impl MediaReader for Files {
    async fn read(&self, id: &str, _: &CancellationToken) -> Result<Option<Bytes>> {
        match tokio::fs::read(self.0.join(id)).await {
            Ok(bytes) => Ok(Some(Bytes::from(bytes))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error(error)),
        }
    }
    async fn path(&self, id: &str, cancel: &CancellationToken) -> Result<Option<PathBuf>> {
        Ok(self
            .media_exists(id, cancel)
            .await?
            .then(|| self.0.join(id)))
    }
}

#[async_trait]
impl SessionFiles for Files {
    async fn media_exists(&self, id: &str, cancel: &CancellationToken) -> Result<bool> {
        Ok(self.read(id, cancel).await?.is_some())
    }
    async fn write_media(&self, id: &str, bytes: Bytes, _: &CancellationToken) -> Result<()> {
        tokio::fs::write(self.0.join(id), bytes)
            .await
            .map_err(io_error)
    }
    async fn write_file(&self, name: &str, bytes: Bytes, _: &CancellationToken) -> Result<FileRef> {
        let path = self.0.join(name);
        tokio::fs::write(&path, &bytes).await.map_err(io_error)?;
        Ok(FileRef {
            name: name.into(),
            path: Some(path),
            bytes: bytes.len() as u64,
        })
    }
}

struct Config(Document);

#[async_trait]
impl ConfigSource for Config {
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        Ok(Arc::new(Self(self.0.clone())))
    }
}

impl ConfigSnapshot for Config {
    fn model(&self, _: &str) -> Result<ModelBinding> {
        Ok(settings().model)
    }
    fn provider(&self, name: &str) -> Result<Arc<ProviderConfig>> {
        Ok(Arc::new(ProviderConfig {
            name: name.into(),
            protocol: ProviderProtocol::OpenAi,
            base_url: String::new(),
            api_key: String::new(),
            options: object(json!({"max_retries": self.0["retries"], "max_retry_delay": 0})),
        }))
    }
    fn template(&self, _: Option<&str>) -> Result<AgentTemplate> {
        panic!("S3 injects effective settings")
    }
    fn expand_prompt(&self, _: &str, _: &str) -> Option<String> {
        panic!("S3 expands input")
    }
    fn effective(&self) -> &Document {
        &self.0
    }
}

#[derive(Default)]
struct FakeProvider {
    scripts: Mutex<VecDeque<Vec<Step>>>,
    requests: Mutex<Vec<ModelRequest>>,
}

struct Step {
    frame: Result<ModelFrame>,
    blocks: Vec<ContentBlock>,
    pending_tools: Vec<ToolDelta>,
    hold: bool,
}

impl Step {
    fn frame(frame: ModelFrame) -> Self {
        Self {
            frame: Ok(frame),
            blocks: Vec::new(),
            pending_tools: Vec::new(),
            hold: false,
        }
    }
}

#[derive(Default)]
struct Progress(Mutex<StreamSnapshot>);

impl ModelProgress for Progress {
    fn snapshot(&self) -> StreamSnapshot {
        let progress = self.0.lock().unwrap();
        StreamSnapshot {
            attempt: progress.attempt,
            blocks: progress.blocks.clone(),
            pending_tools: progress.pending_tools.clone(),
            unfinished_tool_calls: progress.unfinished_tool_calls,
        }
    }
}

#[async_trait]
impl ModelProvider for FakeProvider {
    async fn generate(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelCall> {
        self.requests.lock().unwrap().push(request);
        let script = self
            .scripts
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected Provider request");
        let progress = Arc::new(Progress::default());
        let work = progress.clone();
        let frames = async_stream::stream! {
            for step in script {
                if step.hold {
                    cancel.cancelled().await;
                    yield Err(cancelled());
                    break;
                }
                {
                    let mut state = work.0.lock().unwrap();
                    if let Ok(ModelFrame::AttemptStarted(attempt)) = &step.frame {
                        *state = StreamSnapshot { attempt: Some(*attempt), ..StreamSnapshot::default() };
                    }
                    if !step.blocks.is_empty() { state.blocks = step.blocks; }
                    state.unfinished_tool_calls = step.pending_tools.len();
                    state.pending_tools = step.pending_tools;
                }
                yield step.frame;
            }
        };
        Ok(ModelCall {
            frames: Box::pin(frames),
            progress,
        })
    }
}

#[derive(Default)]
struct TestTools {
    invocations: AtomicUsize,
    hold: Notify,
    exited: Notify,
    release: Notify,
}

#[async_trait]
impl ToolExecutor for TestTools {
    fn resolve(&self, reference: &str) -> Result<ToolDefinition> {
        Ok(ToolDefinition {
            name: reference.into(),
            namespace: "Test".into(),
            llm_name: None,
            description: "Test port adapter".into(),
            params: ["mode", "path", "content"]
                .into_iter()
                .map(|name| object(json!({"name": name})))
                .collect(),
            strict_args: true,
        })
    }
    async fn execute(&self, request: ToolRequest, cancel: CancellationToken) -> Result<ToolOutput> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        assert!(request.yolo);
        assert_eq!(request.model.model_name, "test/full-model");
        let content = match request.call.arguments["mode"].as_str().unwrap_or_default() {
            "ask" | "ask_expire" => {
                let time = if request.call.arguments["mode"] == "ask" {
                    Duration::from_secs(10)
                } else {
                    Duration::ZERO
                };
                match request.feedback.ask(Ask {
                    tool_call_id: request.call.id.clone(), questions: vec![object(json!({"id":"answer", "header":"Answer", "question":"Continue?", "multiSelect":false, "options":[]}))], timeout: time,
                }, &cancel).await {
                    Ok(answer) => answer,
                    Err(error) if error.kind == ErrorKind::TimedOut => return Ok(ToolOutput { content: error.detail, success: false, media: Vec::new() }),
                    Err(error) => return Err(error),
                }
            }
            "large" => "λ-body".repeat(20_000),
            "abandon_ask" => {
                let mut ask = Box::pin(request.feedback.ask(
                    Ask {
                        tool_call_id: request.call.id.clone(),
                        questions: vec![object(json!({"id":"x", "question":"Still there?"}))],
                        timeout: Duration::from_secs(30),
                    },
                    &cancel,
                ));
                tokio::select! {
                    result = &mut ask => return result.map(|content| ToolOutput { content, success: true, media: Vec::new() }),
                    _ = self.release.notified() => {},
                }
                "tool abandoned its own feedback wait".into()
            }
            "block" => {
                request
                    .feedback
                    .interruption_hint(&request.call.id, "processing stopped".into());
                self.hold.notify_one();
                cancel.cancelled().await;
                self.exited.notify_one();
                self.release.notified().await;
                return Err(cancelled());
            }
            "infra" => {
                return Err(GatewayError::new(
                    ErrorKind::Unavailable,
                    "tool executor unavailable",
                ));
            }
            "failed" => {
                return Ok(ToolOutput {
                    content: "tool reported failure".into(),
                    success: false,
                    media: Vec::new(),
                });
            }
            _ => {
                let path = "written.txt";
                let result = request
                    .files
                    .as_ref()
                    .unwrap()
                    .write_file(path, Bytes::from_static(b"real file output"), &cancel)
                    .await?;
                assert!(
                    result
                        .path
                        .as_ref()
                        .unwrap()
                        .starts_with(request.workspace.as_ref().unwrap())
                );
                request
                    .events
                    .emit(ToolEvent::Notice {
                        kind: "notice".into(),
                        fields: object(json!({"message": "test write", "level":"info"})),
                    })
                    .await?;
                request.events.emit(ToolEvent::Fact { kind: "diff_content".into(), fields: object(json!({
                    "path": path, "new_text": "real file output", "old_start_line": 1, "new_start_line": 1,
                    "tool_call_id": "spoofed", "request_id": "spoofed",
                })) }).await?;
                tokio::fs::read_to_string(result.path.unwrap())
                    .await
                    .map_err(io_error)?
            }
        };
        Ok(ToolOutput {
            content,
            success: true,
            media: Vec::new(),
        })
    }
}

struct OptionalPorts {
    path: PathBuf,
    fail_spill: bool,
}

struct TestSpill {
    path: PathBuf,
    fail: bool,
}

#[async_trait]
impl CacheLedger for OptionalPorts {
    async fn record(
        &self,
        observation: CacheObservation,
        _: &CancellationToken,
    ) -> Result<Option<Document>> {
        assert_eq!(observation.purpose, "main");
        assert!(observation.advance_head);
        if observation.parts[0].label == "error" {
            return Err(GatewayError::new(
                ErrorKind::Unavailable,
                "cache DB stalled",
            ));
        }
        Ok(Some(object(
            json!({ "expected": 20, "verdict": "hit", "diverged": "" }),
        )))
    }
    async fn report(&self, _: &str, _: usize, _: &CancellationToken) -> Result<Document> {
        panic!("S3 reads report")
    }
    async fn clear(&self, _: &str, _: &CancellationToken) -> Result<()> {
        panic!("S3 owns lifecycle")
    }
}

#[async_trait]
impl SpillStore for OptionalPorts {
    async fn open(&self, _: &CancellationToken) -> Result<Box<dyn SpillWriter>> {
        Ok(Box::new(TestSpill {
            path: self.path.clone(),
            fail: self.fail_spill,
        }))
    }
}

#[async_trait]
impl SpillWriter for TestSpill {
    async fn write(&mut self, text: &str, _: &CancellationToken) -> Result<()> {
        tokio::fs::write(&self.path, text).await.map_err(io_error)?;
        if self.fail {
            return Err(GatewayError::new(
                ErrorKind::Internal,
                "injected spill failure",
            ));
        }
        Ok(())
    }
    async fn finish(self: Box<Self>) -> Result<crate::boundary::storage::SpillReport> {
        Ok(crate::boundary::storage::SpillReport {
            path: self.path,
            capped: false,
        })
    }
    async fn discard(self: Box<Self>) -> Result<()> {
        tokio::fs::remove_file(&self.path).await.map_err(io_error)
    }
}

#[derive(Default)]
struct Pending {
    messages: Vec<InboundMessage>,
    reservations: usize,
    dispositions: Vec<SteerDisposition>,
    error: bool,
}

struct Inbox(Arc<Mutex<Pending>>);

struct Batch {
    messages: Vec<InboundMessage>,
    pending: Arc<Mutex<Pending>>,
}

#[async_trait]
impl TurnInbox for Inbox {
    async fn try_reserve(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<Option<Box<dyn SteerBatch>>> {
        check_cancel(cancel)?;
        let mut pending = self.0.lock().unwrap();
        pending.reservations += 1;
        let messages = std::mem::take(&mut pending.messages);
        Ok((!messages.is_empty()).then(|| {
            Box::new(Batch {
                messages,
                pending: self.0.clone(),
            }) as _
        }))
    }
}

#[async_trait]
impl SteerBatch for Batch {
    fn messages(&self) -> &[InboundMessage] {
        &self.messages
    }
    async fn settle(self: Box<Self>, disposition: SteerDisposition) -> Result<()> {
        let mut pending = self.pending.lock().unwrap();
        pending.dispositions.push(disposition);
        if disposition == SteerDisposition::Retry {
            pending.messages.splice(0..0, self.messages);
        }
        if pending.error {
            return Err(GatewayError::new(
                ErrorKind::Internal,
                "settlement failed after recording it",
            ));
        }
        Ok(())
    }
}

struct Fixture {
    temp: TempDir,
    log: Arc<Disk>,
    bus: Arc<Bus>,
    provider: Arc<FakeProvider>,
    tools: Arc<TestTools>,
    pending: Arc<Mutex<Pending>>,
    factory: Arc<dyn AgentFactory>,
}

impl Fixture {
    fn new(scripts: Vec<Vec<Step>>) -> Self {
        Self::policy(scripts, true, 1)
    }
    fn policy(scripts: Vec<Vec<Step>>, steer: bool, retries: u32) -> Self {
        Self::with_spill(scripts, steer, retries, false)
    }

    fn with_spill(scripts: Vec<Vec<Step>>, steer: bool, retries: u32, fail_spill: bool) -> Self {
        let temp = TempDir::new().unwrap();
        let optional = Arc::new(OptionalPorts {
            path: temp.path().join("spill.txt"),
            fail_spill,
        });
        let log = Arc::new(Disk {
            path: temp.path().join("history.jsonl"),
            fault: Mutex::new(None),
            batches: Mutex::new(Vec::new()),
        });
        let provider = Arc::new(FakeProvider {
            scripts: Mutex::new(scripts.into()),
            ..FakeProvider::default()
        });
        let tools = Arc::new(TestTools::default());
        let factory = new(AgentDependencies {
            config: Arc::new(Config(object(json!({"steer": steer, "retries": retries})))),
            provider: provider.clone(),
            tools: tools.clone(),
            cache: optional.clone(),
            spills: optional,
        })
        .unwrap();
        Self {
            temp,
            log,
            bus: Arc::new(Bus::default()),
            provider,
            tools,
            pending: Arc::new(Mutex::new(Pending::default())),
            factory,
        }
    }

    async fn open(&self, mut settings: AgentSettings) -> Box<dyn Agent> {
        settings.workspace = Some(self.temp.path().to_owned());
        self.factory
            .open(
                AgentSession {
                    session_id: SID.into(),
                    settings,
                    history: self.log.clone(),
                    files: Arc::new(Files(self.temp.path().to_owned())),
                    events: self.bus.clone(),
                    memory: None,
                },
                &CancellationToken::new(),
            )
            .await
            .unwrap()
    }

    fn input(&self, id: &str) -> TurnInput {
        TurnInput {
            context: context(id),
            messages: vec![message(id)],
            inbox: Box::new(Inbox(self.pending.clone())),
        }
    }
}

fn context(id: &str) -> RequestContext {
    RequestContext {
        session_id: SID.into(),
        request_id: id.into(),
        client_id: Some("client".into()),
    }
}

fn message(id: &str) -> InboundMessage {
    InboundMessage {
        context: context(id),
        content: format!("message {id}"),
        media: Vec::new(),
        tool_call_id: None,
        origin_session_id: None,
        sender: None,
    }
}

fn settings() -> AgentSettings {
    AgentSettings {
        model: ModelBinding {
            model_id: Some("test".into()),
            model_name: "test/full-model".into(),
            provider_name: "test-provider".into(),
            display_name: None,
            vision: true,
            context_window_tokens: 256_000,
            keep_recent_tokens: 12_000,
        },
        workspace: None,
        system_prompt: "system".into(),
        append_system_prompt: Some("append".into()),
        tool_refs: vec!["Write".into()],
        rule_patterns: Vec::new(),
        skill_patterns: Vec::new(),
        max_turns: None,
        yolo: true,
        thinking: Some(true),
        reasoning_effort: Some("high".into()),
    }
}

fn completed(blocks: Vec<ContentBlock>, reason: &str, attempted: bool) -> Step {
    Step::frame(ModelFrame::Completed {
        blocks,
        tool_attempted: attempted,
        cache_parts: Vec::new(),
        usage: Usage {
            prompt_tokens: 20,
            completion_tokens: 3,
            cached_tokens: 4,
            model: "test/full-model".into(),
            request_id: "provider-call".into(),
            stop_reason: Some(reason.into()),
            ..Usage::default()
        },
    })
}

fn text(body: &str) -> Vec<Step> {
    vec![
        Step::frame(ModelFrame::AttemptStarted(1)),
        Step::frame(ModelFrame::Text(body.into())),
        completed(vec![ContentBlock::Text(body.into())], "stop", false),
    ]
}

fn tool(id: &str, mode: &str) -> ContentBlock {
    ContentBlock::ToolUse(ToolCall {
        id: id.into(),
        name: "Write".into(),
        arguments: object(json!({"mode": mode})),
        arguments_error: None,
    })
}

fn call_script(calls: Vec<ContentBlock>) -> Vec<Step> {
    vec![
        Step::frame(ModelFrame::AttemptStarted(1)),
        completed(calls, "tool_calls", true),
    ]
}

fn settled(result: Result<TurnOutcome>) -> Document {
    match result.unwrap() {
        TurnOutcome::Settled(payload) => payload,
        TurnOutcome::Interrupted => panic!("unexpected interrupt"),
    }
}

fn assert_chain(records: &[Document]) {
    let mut previous = None;
    let mut ids = HashSet::new();
    for record in records {
        let id = record["uuid"].as_str().unwrap();
        assert!(ids.insert(id));
        assert_eq!(record.get("parent_uuid").and_then(Value::as_str), previous);
        assert!(record["ts"].as_str().is_some());
        previous = Some(id);
    }
}

async fn run_roundtrip(base: Option<&Path>) {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("fresh-call", "write")]),
        text("file read and saved"),
        text("continued after reopening"),
    ]);
    if let Some(base) = base {
        let bytes = tokio::fs::read(base).await.unwrap();
        tokio::fs::write(&fixture.log.path, bytes).await.unwrap();
    }
    let mut agent = fixture.open(settings()).await;
    let mut request = fixture.input("s4-first");
    request.messages[0].origin_session_id = Some("parent-test".into());
    request.messages[0].sender = Some(MessageSender::Wake);
    request.messages[0].media.push(MediaRef {
        id: "fixture-image".into(),
        mime: "image/png".into(),
        bytes: 12,
        width: 1,
        height: 1,
        name: None,
    });
    let payload = settled(agent.run_turn(request, CancellationToken::new()).await);
    assert_eq!(payload["result"], "file read and saved");
    assert_eq!(
        payload["usage"],
        json!({"input_tokens": 40, "output_tokens": 6, "cached_tokens": 8})
    );
    assert_eq!(payload["num_turns"], 2);
    assert_eq!(
        tokio::fs::read_to_string(fixture.temp.path().join("written.txt"))
            .await
            .unwrap(),
        "real file output"
    );
    let records = fixture.log.all().await;
    assert_chain(&records);
    let last = records.last().unwrap();
    assert_eq!(last["uuid"], payload["done_event"]["uuid"]);
    assert_eq!(last["created_at"], payload["done_event"]["created_at"]);
    let result = &records[records.len() - 2];
    assert_eq!(result["type"], "turn_result");
    assert_eq!(result["uuid"], payload["uuid"]);
    assert_eq!(result["created_at"], payload["created_at"]);
    assert!(!result.contains_key("result"));
    let fact = records
        .iter()
        .find(|record| record.get("type").is_some_and(|v| v == "diff_content"))
        .unwrap();
    assert_eq!(fact["request_id"], "s4-first");
    assert_eq!(fact["tool_call_id"], "fresh-call");
    assert!(
        fixture
            .log
            .batches
            .lock()
            .unwrap()
            .contains(&vec!["assistant".to_owned(), "tool".to_owned()])
    );
    let kinds = fixture.bus.kinds();
    assert_eq!(
        &kinds[..3],
        [
            "user_message_committed",
            "user_message_accepted",
            "turn_started"
        ]
    );
    let position = |kind| kinds.iter().position(|seen| seen == kind).unwrap();
    assert!(position("tool_call") < position("diff_content"));
    assert!(position("diff_content") < position("assistant_turn"));
    assert!(position("assistant_turn") < position("tool_result_turn"));
    assert!(
        !kinds
            .iter()
            .any(|kind| kind == "turn_result" || kind == "done")
    );
    agent.close().await.unwrap();
    let mut reopened = fixture.open(settings()).await;
    let payload = settled(
        reopened
            .run_turn(fixture.input("s4-reopen"), CancellationToken::new())
            .await,
    );
    assert_eq!(payload["result"], "continued after reopening");
    assert_chain(&fixture.log.all().await);
    {
        let requests = fixture.provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let messages = &requests[2].snapshot.messages;
        assert!(
            matches!(&messages[0].content, ModelContent::System(text) if text == "system\n\nappend")
        );
        assert!(requests[2].media.is_some());
        assert_eq!(requests[2].reasoning_effort.as_deref(), Some("high"));
        assert_eq!(requests[2].thinking, Some(true));
        assert!(messages.iter().any(|m| matches!(&m.content, ModelContent::User { text, origin_session_id, media } if text == "message s4-first" && origin_session_id.as_deref() == Some("parent-test") && media.len() == 1)));
        for (id, output) in [
            ("fresh-call", "real file output"),
            ("call_0_0", "synthetic payload λ"),
        ] {
            if id == "call_0_0" && base.is_none() {
                continue;
            }
            assert!(messages.windows(2).any(|window| matches!((&window[0].content, &window[1].content),
                (ModelContent::Assistant(blocks), ModelContent::Tool { tool_call_id, text, .. })
                    if blocks.iter().any(|block| matches!(block, ContentBlock::ToolUse(call) if call.id == id)) && tool_call_id == id && text.contains(output))));
        }
        for text in [Some("file read and saved"), base.map(|_| "read complete ✓")]
            .into_iter()
            .flatten()
        {
            assert!(messages.iter().any(|m| matches!(&m.content, ModelContent::Assistant(blocks) if blocks.iter().any(|block| matches!(block, ContentBlock::Text(body) if body == text)))));
        }
    }
    if base.is_some()
        && let Some(out) = std::env::var_os("WING_S4_EVIDENCE")
    {
        let path = PathBuf::from(out).join("roundtrip.jsonl");
        tokio::fs::copy(&fixture.log.path, &path).await.unwrap();
        println!("Rust candidate appended history at {}", path.display());
    }
}

#[tokio::test]
async fn full_turn_real_file_and_cold_reopen() {
    run_roundtrip(None).await;
}

#[tokio::test]
#[ignore = "requires the real BASE Python gateway sample at WING_S4_BASE_HISTORY"]
async fn base_python_history_roundtrip() {
    let path =
        PathBuf::from(std::env::var_os("WING_S4_BASE_HISTORY").expect("BASE disk sample path"));
    run_roundtrip(Some(&path)).await;
}

#[tokio::test]
async fn ask_is_targeted_and_settled_once() {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("ask-real", "ask")]),
        text("answer received"),
    ]);
    let mut agent = fixture.open(settings()).await;
    let control = agent.control();
    let input = fixture.input("asking");
    let task = tokio::spawn(async move { agent.run_turn(input, CancellationToken::new()).await });
    fixture.bus.wait_for("ask").await;
    let answer = |id: &str, sid: &str, content: &str| FeedbackAnswer {
        context: RequestContext {
            session_id: sid.into(),
            ..context("answer")
        },
        tool_call_id: id.into(),
        content: content.into(),
        origin_session_id: Some("reply-source".into()),
    };
    let token = CancellationToken::new();
    assert!(
        control
            .answer(answer("other", SID, "bad"), &token)
            .await
            .is_err()
    );
    assert!(
        control
            .answer(answer("ask-real", "other", "bad"), &token)
            .await
            .is_err()
    );
    control
        .answer(answer("ask-real", SID, "Answer: yes"), &token)
        .await
        .unwrap();
    assert!(
        control
            .answer(answer("ask-real", SID, "duplicate"), &token)
            .await
            .is_err()
    );
    assert_eq!(settled(task.await.unwrap())["result"], "answer received");
    let records = fixture.log.all().await;
    let ask_records = records
        .iter()
        .filter(|record| {
            record
                .get("type")
                .is_some_and(|kind| kind == "ask" || kind == "ask_settled")
        })
        .collect::<Vec<_>>();
    assert_eq!(ask_records.len(), 2);
    assert_eq!(ask_records[1]["answer"], "Answer: yes");
    assert_eq!(ask_records[1]["state"], "answered");
    assert_eq!(ask_records[1]["questions"], ask_records[0]["questions"]);
    assert_eq!(ask_records[1]["request_id"], "asking");
}

#[tokio::test]
async fn ask_expires_and_keeps_a_tool_result() {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("ask-expire", "ask_expire")]),
        text("continued"),
    ]);
    let mut agent = fixture.open(settings()).await;
    assert_eq!(
        settled(
            agent
                .run_turn(fixture.input("expiry"), CancellationToken::new())
                .await
        )["subtype"],
        "success"
    );
    let records = fixture.log.all().await;
    assert!(
        records
            .iter()
            .any(|record| record.get("state").is_some_and(|state| state == "expired"))
    );
    assert!(records.iter().any(|record| {
        record
            .get("tool_success")
            .is_some_and(|success| success == false)
    }));
}

#[tokio::test]
async fn interruption_waits_for_executor_and_keeps_confirmed_sibling() {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("blocked", "block"), tool("written", "write")]),
        text("after interrupt"),
    ]);
    let mut agent = fixture.open(settings()).await;
    let cancel = CancellationToken::new();
    let input = fixture.input("interrupted-tool");
    let child = cancel.clone();
    let task = tokio::spawn(async move {
        let result = agent.run_turn(input, child).await;
        (agent, result)
    });
    fixture.tools.hold.notified().await;
    fixture.bus.wait_for("tool_call_result").await;
    cancel.cancel();
    fixture.tools.exited.notified().await;
    assert!(!task.is_finished());
    fixture.tools.release.notify_one();
    let (mut agent, result) = task.await.unwrap();
    assert!(matches!(result.unwrap(), TurnOutcome::Interrupted));
    let mut records = fixture.log.all().await;
    assert_chain(&records);
    assert!(records.iter().any(|r| {
        r.get("tool_call_id").is_some_and(|id| id == "blocked")
            && r.get("content")
                .is_some_and(|body| body.as_str().unwrap().contains("processing stopped"))
    }));
    assert!(
        records
            .iter()
            .any(|r| r.get("tool_call_id").is_some_and(|id| id == "written")
                && r.get("tool_success").is_some_and(|success| success == true))
    );
    assert!(
        !records
            .iter()
            .any(|r| r.get("type").is_some_and(|kind| kind == "done"))
    );
    let mut interrupted = event_record(&identified(event(
        &context("interrupt-control"),
        "interrupted",
        object(json!({"dropped_request_ids": []})),
    )));
    interrupted.insert("parent_uuid".into(), records.pop().unwrap()["uuid"].clone());
    interrupted.insert("ts".into(), json!(history::now()));
    let interrupted_uuid = interrupted["uuid"].clone();
    fixture
        .log
        .append(vec![interrupted], &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        settled(
            agent
                .run_turn(fixture.input("after"), CancellationToken::new())
                .await
        )["result"],
        "after interrupt"
    );
    let records = fixture.log.all().await;
    assert_chain(&records);
    let index = records
        .iter()
        .position(|record| record["uuid"] == interrupted_uuid)
        .unwrap();
    assert_eq!(records[index + 1]["parent_uuid"], interrupted_uuid);
}

#[tokio::test]
async fn stream_interrupt_preserves_only_terminal_calls() {
    let draft = ToolDelta {
        id: "unfinished".into(),
        name: "Write".into(),
        args_fragment: "{".into(),
        is_final: false,
    };
    let mut delta = Step::frame(ModelFrame::ToolDelta(draft.clone()));
    delta.blocks = vec![
        ContentBlock::Text("saved partial".into()),
        tool("finished", "write"),
    ];
    delta.pending_tools = vec![draft];
    let mut hold = Step::frame(ModelFrame::Reasoning("unreachable".into()));
    hold.hold = true;
    let fixture = Fixture::new(vec![vec![
        Step::frame(ModelFrame::AttemptStarted(1)),
        delta,
        hold,
    ]]);
    let mut agent = fixture.open(settings()).await;
    let control = agent.control();
    let cancel = CancellationToken::new();
    let input = fixture.input("partial");
    let child = cancel.clone();
    let task = tokio::spawn(async move { agent.run_turn(input, child).await });
    fixture.bus.wait_for("tool_call_stream").await;
    assert_eq!(control.live_snapshot().unfinished_tool_calls, 1);
    cancel.cancel();
    assert!(matches!(
        task.await.unwrap().unwrap(),
        TurnOutcome::Interrupted
    ));
    let records = fixture.log.all().await;
    assert_eq!(records[3]["stop_reason"], "interrupted");
    assert_eq!(records[3]["content_blocks"][0]["text"], "saved partial");
    assert_eq!(records[4]["tool_call_id"], "finished");
    assert_eq!(records[4]["tool_success"], false);
    assert_eq!(fixture.tools.invocations.load(Ordering::SeqCst), 0);
    assert!(control.live_snapshot().blocks.is_empty());
}

#[tokio::test]
async fn invalid_generations_retry_without_saving_reasoning_only() {
    let fixture = Fixture::policy(
        vec![
            vec![completed(
                vec![ContentBlock::Thinking {
                    text: "discarded".into(),
                    signature: None,
                    redacted: false,
                }],
                "stop",
                false,
            )],
            vec![completed(
                vec![ContentBlock::Text("saved clipped text".into())],
                "length",
                true,
            )],
            text("valid"),
        ],
        true,
        2,
    );
    let mut agent = fixture.open(settings()).await;
    let payload = settled(
        agent
            .run_turn(fixture.input("retry"), CancellationToken::new())
            .await,
    );
    assert_eq!(payload["num_turns"], 1);
    assert_eq!(payload["usage"]["input_tokens"], 60);
    assert_eq!(payload["result"], "valid");
    let requests = fixture.provider.requests.lock().unwrap();
    assert_eq!(requests[1].snapshot.messages.len(), 2);
    assert_eq!(requests[2].snapshot.messages.len(), 3);
    assert_eq!(
        fixture
            .bus
            .kinds()
            .iter()
            .filter(|kind| *kind == "notice")
            .count(),
        2
    );
}

#[tokio::test]
async fn malformed_and_unknown_tools_do_not_execute_or_take_steer() {
    let mut malformed = tool("malformed", "write");
    if let ContentBlock::ToolUse(call) = &mut malformed {
        call.arguments_error = Some("broken JSON".into());
    }
    let mut unknown = tool("unknown", "write");
    if let ContentBlock::ToolUse(call) = &mut unknown {
        call.name = "Unapproved".into();
    }
    let fixture = Fixture::new(vec![
        call_script(vec![malformed, unknown]),
        text("retry answer"),
    ]);
    let mut agent = fixture.open(settings()).await;
    fixture
        .pending
        .lock()
        .unwrap()
        .messages
        .push(message("late"));
    assert_eq!(
        settled(
            agent
                .run_turn(fixture.input("bad-args"), CancellationToken::new())
                .await
        )["subtype"],
        "success"
    );
    assert_eq!(fixture.tools.invocations.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.pending.lock().unwrap().reservations, 0);
    let records = fixture.log.all().await;
    for (id, detail) in [
        ("malformed", "broken JSON"),
        ("unknown", "don't have permission"),
    ] {
        let result = records
            .iter()
            .find(|r| r.get("tool_call_id").is_some_and(|v| v == id))
            .unwrap();
        assert_eq!(result["tool_success"], false);
        assert!(result["content"].as_str().unwrap().contains(detail));
    }
}

#[tokio::test]
async fn max_turns_preserves_pair_but_does_not_reserve() {
    let fixture = Fixture::new(vec![call_script(vec![tool("only", "failed")])]);
    let mut settings = settings();
    settings.max_turns = Some(1);
    let mut agent = fixture.open(settings).await;
    fixture
        .pending
        .lock()
        .unwrap()
        .messages
        .push(message("late"));
    let payload = settled(
        agent
            .run_turn(fixture.input("limited"), CancellationToken::new())
            .await,
    );
    assert_eq!(payload["subtype"], "error_max_turns");
    assert_eq!(payload["errors"], json!(["Reached max turns limit: 1"]));
    assert_eq!(payload["num_turns"], 1);
    assert_eq!(fixture.pending.lock().unwrap().reservations, 0);
    let rows = fixture.log.all().await;
    assert_eq!(rows[4]["tool_call_id"], "only");
    assert_eq!(rows[4]["tool_success"], false);
}

#[tokio::test]
async fn steer_commit_publishes_after_tool_batch_and_before_next_request() {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("before-steer", "failed")]),
        text("steered"),
    ]);
    let mut agent = fixture.open(settings()).await;
    let mut first = message("late1");
    first.origin_session_id = Some("remote".into());
    let mut second = message("late2");
    second.sender = Some(MessageSender::Wake);
    fixture
        .pending
        .lock()
        .unwrap()
        .messages
        .extend([first, second]);
    let payload = settled(
        agent
            .run_turn(fixture.input("start"), CancellationToken::new())
            .await,
    );
    assert_eq!(payload["result"], "steered");
    assert_eq!(
        fixture.pending.lock().unwrap().dispositions,
        [SteerDisposition::Committed]
    );
    let records = fixture.log.all().await;
    assert_eq!(records[5]["content"], "message late1\nmessage late2");
    assert_eq!(records[5]["sender"], "mixed");
    assert!(!records[5].contains_key("origin_session_id"));
    assert_eq!(records[7]["origin_request_id"], "late2");
    let requests = fixture.provider.requests.lock().unwrap();
    assert!(
        matches!(&requests[1].snapshot.messages.last().unwrap().content, ModelContent::User { text, .. } if text == "message late1\nmessage late2")
    );
}

#[tokio::test]
async fn known_disk_rollback_and_unknown_append_have_different_outcomes() {
    for fault in [Fault::Rollback, Fault::Uncertain] {
        let fixture = Fixture::new(vec![text("only used for the next turn")]);
        let mut agent = fixture.open(settings()).await;
        *fixture.log.fault.lock().unwrap() = Some(("user", fault));
        let result = agent
            .run_turn(fixture.input("faulting"), CancellationToken::new())
            .await;
        assert!(
            !fixture
                .bus
                .kinds()
                .iter()
                .any(|kind| kind == "user_message_committed")
        );
        let records = fixture.log.all().await;
        if fault == Fault::Rollback {
            assert_eq!(settled(result)["subtype"], "error_during_execution");
            assert!(!records.iter().any(|r| r["role"] == "user"));
            assert_eq!(
                settled(
                    agent
                        .run_turn(fixture.input("retry"), CancellationToken::new())
                        .await
                )["subtype"],
                "success"
            );
        } else {
            assert!(matches!(result, Err(error) if error.kind == ErrorKind::WriteUncertain));
            assert_eq!(records[0]["role"], "user");
            assert!(
                !fixture
                    .bus
                    .kinds()
                    .iter()
                    .any(|kind| kind == "user_messages_dropped")
            );
            assert!(agent.control().request_snapshot().is_err());
            assert!(
                matches!(agent.run_turn(fixture.input("never"), CancellationToken::new()).await, Err(error) if error.kind == ErrorKind::WriteUncertain)
            );
            let mut reopened = fixture.open(settings()).await;
            assert_eq!(
                settled(
                    reopened
                        .run_turn(fixture.input("recover"), CancellationToken::new())
                        .await
                )["subtype"],
                "success"
            );
        }
        assert_chain(&fixture.log.all().await);
    }
}

#[tokio::test]
async fn fact_failure_and_broadcast_failure_keep_real_effect_but_differ_on_disk() {
    for fail_storage in [true, false] {
        let fixture = Fixture::new(vec![call_script(vec![tool("fact", "write")])]);
        let mut agent = fixture.open(settings()).await;
        if fail_storage {
            *fixture.log.fault.lock().unwrap() = Some(("diff_content", Fault::Rollback));
        } else {
            *fixture.bus.reject.lock().unwrap() = Some("diff_content");
        }
        let result = settled(
            agent
                .run_turn(fixture.input("write"), CancellationToken::new())
                .await,
        );
        assert_eq!(result["subtype"], "error_during_execution");
        let error = result["errors"][0].as_str().unwrap();
        assert!(error.contains(if fail_storage {
            "fact could not be saved"
        } else {
            "publication failed after fact commit"
        }));
        assert!(fixture.temp.path().join("written.txt").is_file());
        let rows = fixture.log.all().await;
        assert_eq!(
            rows.iter()
                .any(|row| row.get("type").is_some_and(|v| v == "diff_content")),
            !fail_storage
        );
        assert_chain(&rows);
    }
}

#[tokio::test]
async fn steer_settles_rollback_and_uncertain_at_commit_boundary() {
    for (fault, expected) in [
        (Fault::Rollback, SteerDisposition::Retry),
        (Fault::Uncertain, SteerDisposition::Uncertain),
    ] {
        let fixture = Fixture::new(vec![call_script(vec![tool("first-tool", "failed")])]);
        fixture
            .pending
            .lock()
            .unwrap()
            .messages
            .push(message("steer-fault"));
        *fixture.log.fault.lock().unwrap() = Some(("steer-fault", fault));
        let mut agent = fixture.open(settings()).await;
        let result = agent
            .run_turn(fixture.input("sent"), CancellationToken::new())
            .await;
        let records = fixture.log.all().await;
        let pending = fixture.pending.lock().unwrap();
        assert_eq!(pending.dispositions, [expected]);
        assert_eq!(
            pending.messages.len(),
            usize::from(fault == Fault::Rollback)
        );
        assert!(
            records
                .iter()
                .any(|r| r.get("tool_call_id").is_some_and(|id| id == "first-tool"))
        );
        assert_eq!(fixture.provider.requests.lock().unwrap().len(), 1);
        assert_eq!(
            fixture
                .bus
                .kinds()
                .iter()
                .filter(|kind| *kind == "user_message_committed")
                .count(),
            1
        );
        if fault == Fault::Rollback {
            assert_eq!(settled(result)["subtype"], "error_during_execution");
            assert!(!records.iter().any(|r| {
                r.get("origin_request_id")
                    .is_some_and(|id| id == "steer-fault")
            }));
        } else {
            assert!(matches!(result, Err(error) if error.kind == ErrorKind::WriteUncertain));
            assert!(records.iter().any(|r| {
                r.get("origin_request_id")
                    .is_some_and(|id| id == "steer-fault")
            }));
        }
    }
}

#[tokio::test]
async fn exhaustion_and_provider_error_settle_without_false_success() {
    let provider_error = Step {
        frame: Err(GatewayError::new(ErrorKind::Unavailable, "network failure")),
        ..Step::frame(ModelFrame::Text("unused".into()))
    };
    for script in [
        vec![provider_error],
        vec![completed(vec![], "length", false)],
        vec![],
    ] {
        let fixture = Fixture::policy(vec![script], false, 0);
        let mut agent = fixture.open(settings()).await;
        let payload = settled(
            agent
                .run_turn(fixture.input("error"), CancellationToken::new())
                .await,
        );
        assert_eq!(payload["subtype"], "error_during_execution");
        assert_eq!(payload["num_turns"], 0);
        assert_eq!(payload["error_event"]["type"], "error");
        let records = fixture.log.all().await;
        assert_eq!(records[4]["uuid"], payload["error_event"]["uuid"]);
        assert!(!records.iter().any(|row| row["role"] == "assistant"));
    }
}

#[tokio::test]
async fn tool_infrastructure_failure_is_a_paired_execution_failure() {
    let fixture = Fixture::new(vec![call_script(vec![tool("infra-tool", "infra")])]);
    let mut agent = fixture.open(settings()).await;
    let payload = settled(
        agent
            .run_turn(fixture.input("infra"), CancellationToken::new())
            .await,
    );
    assert_eq!(payload["subtype"], "error_during_execution");
    assert_eq!(payload["errors"][0], "tool executor unavailable");
    let rows = fixture.log.all().await;
    assert_chain(&rows);
    assert_eq!(rows[4]["tool_call_id"], "infra-tool");
    assert_eq!(rows[4]["tool_success"], false);
}

#[tokio::test]
async fn configured_prompt_is_frozen_and_resource_facts_are_projected() {
    let fixture = Fixture::new(vec![]);
    let root = fixture.temp.path();
    tokio::fs::write(root.join("rules.md"), "A rule\r\n")
        .await
        .unwrap();
    tokio::fs::write(
        root.join("SKILL.md"),
        "---\nname: box\ndescription: test skill\n---\nbody stays out of prompt\n",
    )
    .await
    .unwrap();
    let mut s = settings();
    s.rule_patterns = vec!["rules.md".into()];
    s.skill_patterns = vec!["S*.md".into()];
    s.workspace = Some(root.to_owned());
    let mut agent = fixture.open(s.clone()).await;
    let old = agent.control().request_snapshot().unwrap();
    s.append_system_prompt = Some("changed".into());
    s.tool_refs.clear();
    agent.configure(s, &CancellationToken::new()).await.unwrap();
    let new = agent.control().request_snapshot().unwrap();
    assert_eq!(old.prefix.tools.len(), 1);
    assert!(new.prefix.tools.is_empty());
    assert_eq!(
        new.prefix
            .cache_parts
            .iter()
            .map(|part| part.label.as_str())
            .collect::<Vec<_>>(),
        [
            "system:base",
            "system:append",
            &format!("rules:{}/rules.md", root.display()),
            "skills:box"
        ]
    );
    assert_ne!(old.prefix.cache_parts[1].sha, new.prefix.cache_parts[1].sha);
    assert!(
        matches!(&new.prefix.messages[0].content, ModelContent::System(text) if text.starts_with("system\n\nchanged\n\n") && text.contains("A rule\n") && text.contains("## box\ntest skill") && !text.contains("body stays out"))
    );
    assert!(
        agent
            .compact(context("compact"), None, CancellationToken::new())
            .await
            .is_err()
    );
    assert!(
        fixture
            .factory
            .aside(
                AsideRequest {
                    context: context("aside"),
                    question: "question".into(),
                    purpose: None,
                    snapshot: new,
                    files: Arc::new(Files(root.to_owned())),
                    events: fixture.bus.clone(),
                },
                CancellationToken::new()
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn final_write_failure_does_not_return_settled_payload() {
    let fixture = Fixture::new(vec![text("finished")]);
    *fixture.log.fault.lock().unwrap() = Some(("turn_result", Fault::Rollback));
    let mut agent = fixture.open(settings()).await;
    let outcome = agent
        .run_turn(fixture.input("fault"), CancellationToken::new())
        .await;
    assert!(matches!(outcome, Err(error) if error.kind == ErrorKind::Internal));
    let records = fixture.log.all().await;
    assert_eq!(records.last().unwrap()["role"], "assistant");
    assert!(fixture.bus.kinds().contains(&"notice".into()));
}

#[tokio::test]
async fn tool_result_spill_preserves_utf8_and_reports_failed_storage() {
    for fail in [false, true] {
        let fixture = Fixture::with_spill(
            vec![call_script(vec![tool("large", "large")]), text("finish")],
            false,
            0,
            fail,
        );
        let mut agent = fixture.open(settings()).await;
        assert_eq!(
            settled(
                agent
                    .run_turn(fixture.input("spill"), CancellationToken::new())
                    .await
            )["subtype"],
            "success"
        );
        let records = fixture.log.all().await;
        let tool_content = records[4]["content"].as_str().unwrap();
        assert!(tool_content.starts_with("λ-body"));
        assert!(tool_content.contains("[truncated, original length: 120000 chars"));
        let spill = fixture.temp.path().join("spill.txt");
        if fail {
            assert!(tool_content.contains("could not be saved to disk"));
            assert!(!spill.exists());
            assert!(fixture.bus.kinds().contains(&"notice".to_owned()));
        } else {
            assert!(tool_content.contains("full result saved to:"));
            assert_eq!(
                tokio::fs::read_to_string(spill).await.unwrap(),
                "λ-body".repeat(20_000)
            );
        }
        let events = fixture.bus.events.lock().unwrap();
        let live = events
            .iter()
            .find(|event| event.kind == "tool_call_result")
            .unwrap();
        assert_eq!(live.fields["tool_result"].as_str().unwrap().len(), 140_000);
    }
}

#[tokio::test]
async fn interrupted_or_abandoned_ask_still_settles_once() {
    for abandon in [true, false] {
        let mode = if abandon { "abandon_ask" } else { "ask" };
        let mut scripts = vec![call_script(vec![tool("ask-id", mode)])];
        if abandon {
            scripts.push(text("completed"));
        }
        let fixture = Fixture::new(scripts);
        let mut agent = fixture.open(settings()).await;
        let input = fixture.input("ask-round");
        let cancel = CancellationToken::new();
        let child = cancel.clone();
        let task = tokio::spawn(async move { agent.run_turn(input, child).await });
        fixture.bus.wait_for("ask").await;
        if abandon {
            fixture.tools.release.notify_one();
        } else {
            cancel.cancel();
        }
        let outcome = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        if abandon {
            assert_eq!(settled(outcome)["subtype"], "success");
        } else {
            assert!(matches!(outcome.unwrap(), TurnOutcome::Interrupted));
        }
        let records = fixture.log.all().await;
        let settlement = records
            .iter()
            .filter(|r| r.get("type").is_some_and(|kind| kind == "ask_settled"))
            .collect::<Vec<_>>();
        assert_eq!(settlement.len(), 1);
        assert_eq!(settlement[0]["state"], "interrupted");
    }
}

#[tokio::test]
async fn provider_retry_replaces_progress_and_keeps_terminal_usage_reason() {
    let mut body = completed(vec![ContentBlock::Text("retained".into())], "length", false);
    if let Ok(ModelFrame::Completed {
        cache_parts, usage, ..
    }) = &mut body.frame
    {
        cache_parts.push(crate::boundary::model::CachePart {
            label: "wire".into(),
            sha: "fake".into(),
            chars: 2,
            source: None,
        });
        usage.prompt_tokens = 0;
        usage.completion_tokens = 0;
        usage.cached_tokens = 0;
    }
    let fixture = Fixture::new(vec![vec![
        Step::frame(ModelFrame::AttemptStarted(1)),
        Step::frame(ModelFrame::Text("abandoned".into())),
        Step::frame(ModelFrame::AttemptStarted(2)),
        Step::frame(ModelFrame::Reasoning("thinking delta".into())),
        Step::frame(ModelFrame::Usage(Usage {
            prompt_tokens: 23,
            completion_tokens: 5,
            cached_tokens: 5,
            model: "test/full-model".into(),
            request_id: "provider-live".into(),
            ..Usage::default()
        })),
        body,
    ]]);
    let mut agent = fixture.open(settings()).await;
    let payload = settled(
        agent
            .run_turn(fixture.input("retry"), CancellationToken::new())
            .await,
    );
    assert_eq!(payload["result"], "retained");
    assert_eq!(payload["usage"]["input_tokens"], 23);
    let records = fixture.log.all().await;
    assert_eq!(records[3]["stop_reason"], "length");
    assert_eq!(records[3]["usage"]["request_id"], "provider-live");
    let events = fixture.bus.events.lock().unwrap();
    assert!(events.iter().any(|event| event.kind == "notice"));
    assert_eq!(
        events
            .iter()
            .find(|event| event.kind == "llm_call_metrics")
            .unwrap()
            .fields["cache_verdict"],
        "hit"
    );
    assert_eq!(
        events
            .iter()
            .find(|event| event.kind == "assistant_turn")
            .unwrap()
            .fields["stop_reason"],
        "max_tokens"
    );
}

#[tokio::test]
async fn hydration_uses_last_leaf_and_ignores_non_history_events() {
    let fixture = Fixture::new(vec![text("next")]);
    let root = history::message_record("system", object(json!({"content": "root"})));
    let make = |parent: &Value, text: &str| {
        let mut row = history::message_record("user", object(json!({"content": text})));
        row.insert("parent_uuid".into(), parent.clone());
        row
    };
    let inactive_leaf = make(&root["uuid"], "inactive");
    let active_leaf = make(&root["uuid"], "active");
    let mut foreign = history::event_record(&identified(event(
        &context("extra"),
        "unsupported_event",
        Document::new(),
    )));
    foreign.insert("parent_uuid".into(), inactive_leaf["uuid"].clone());
    let bad = history::message_record(
        "assistant",
        object(json!({"content": "invalid flat assistant"})),
    );
    let active_id = active_leaf["uuid"].clone();
    fixture
        .log
        .append(
            vec![root, inactive_leaf, active_leaf, foreign, bad],
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut agent = fixture.open(settings()).await;
    let messages = agent.control().request_snapshot().unwrap().prefix.messages;
    assert!(matches!(&messages[1].content, ModelContent::System(text) if text == "root"));
    assert!(matches!(&messages[2].content, ModelContent::User { text, .. } if text == "active"));
    assert_eq!(messages.len(), 3);
    let result = settled(
        agent
            .run_turn(fixture.input("branch"), CancellationToken::new())
            .await,
    );
    assert_eq!(result["subtype"], "success");
    assert_eq!(fixture.log.all().await[5]["parent_uuid"], active_id);
}
