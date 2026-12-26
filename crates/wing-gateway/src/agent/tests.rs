#[path = "aside/tests.rs"]
mod aside_tests;

#[path = "parity_tests.rs"]
mod parity;

#[path = "blocking_tests.rs"]
mod blocking;

use std::{
    collections::{HashSet, VecDeque},
    io::{BufWriter, Write},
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
    read_gate: Mutex<Option<Arc<Notify>>>,
    additional_faults: AtomicUsize,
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
    async fn records(
        &self,
        cancel: CancellationToken,
    ) -> Result<ResultStream<crate::boundary::storage::HistoryRecord>> {
        check_cancel(&cancel)?;
        let gate = self.read_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.notify_one();
            cancel.cancelled().await;
            return Err(cancelled());
        }
        Ok(Box::pin(stream::iter(
            Self::read(self.path.clone())
                .await?
                .into_iter()
                .map(|row| Ok(row.into())),
        )))
    }
    async fn append_records(
        &self,
        records: Vec<crate::boundary::storage::HistoryRecord>,
        cancel: &CancellationToken,
    ) -> Result<()> {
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
                if self
                    .additional_faults
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    })
                    .is_ok()
                {
                    fault.as_ref().map(|(_, fault)| *fault)
                } else {
                    fault.take().map(|(_, fault)| fault)
                }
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
    async fn read_aux(
        &self,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<crate::boundary::json::OwnedDocument>> {
        check_cancel(cancel)?;
        let path = self.path.with_file_name(format!("{key}.json"));
        match tokio::fs::read(&path).await {
            Ok(data) => Ok(Some(
                serde_json::from_slice::<Document>(&data)
                    .unwrap_or_else(|_| object(json!({"corrupt": true})))
                    .into(),
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error(error)),
        }
    }
    async fn write_aux_owned(
        &self,
        key: &str,
        data: crate::boundary::json::OwnedDocument,
        cancel: &CancellationToken,
    ) -> Result<()> {
        check_cancel(cancel)?;
        let path = self.path.with_file_name(format!("{key}.json"));
        tokio::task::spawn_blocking(move || {
            let mut staged =
                tempfile::NamedTempFile::new_in(path.parent().unwrap()).map_err(io_error)?;
            {
                let mut writer = BufWriter::new(staged.as_file_mut());
                serde_json::to_writer(&mut writer, &data)
                    .map_err(|error| io_error(error.into()))?;
                writer.flush().map_err(io_error)?;
            }
            staged.as_file().sync_all().map_err(io_error)?;
            staged
                .persist(path)
                .map_err(|error| io_error(error.error))?;
            Ok(())
        })
        .await
        .unwrap()
    }
    async fn delete_aux(&self, key: &str, cancel: &CancellationToken) -> Result<()> {
        check_cancel(cancel)?;
        let path = self.path.with_file_name(format!("{key}.json"));
        match tokio::fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io_error(error)),
        }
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
            extensions_from_catalog: false,
            name: name.into(),
            protocol: ProviderProtocol::OpenAi,
            base_url: String::new(),
            api_key: String::new(),
            options: object(json!({"max_retries": self.0["retries"], "max_retry_delay": 0})),
        }))
    }
    fn template(&self, name: Option<&str>) -> Result<AgentTemplate> {
        assert_eq!(name, Some("agent-pool"));
        Ok(AgentTemplate {
            name: "agent-pool".into(),
            model: settings().model,
            system_prompt: "system".into(),
            tool_refs: vec!["AskUserQuestion".into()],
            skill_patterns: Vec::new(),
            rule_patterns: Vec::new(),
            max_turns: None,
            yolo: Some(true),
        })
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
    entered: Notify,
    batch_gate: CancellationToken,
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
                .map(|name| object(json!({"name": name,"type":"string"})))
                .collect(),
            strict_args: true,
        })
    }
    async fn execute(&self, request: ToolRequest, cancel: CancellationToken) -> Result<ToolOutput> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        assert!(request.yolo);
        assert_eq!(request.model.model_name, "test/full-model");
        let content = match request.call.arguments["mode"].as_str().unwrap_or_default() {
            "bad_event" => {
                request
                    .events
                    .emit(ToolEvent::Fact {
                        kind: "done".into(),
                        fields: Document::new(),
                    })
                    .await?;
                unreachable!()
            }
            "bad_ask" => {
                let answer = request
                    .feedback
                    .ask(
                        Ask {
                            tool_call_id: "wrong-id".into(),
                            questions: Vec::new(),
                            timeout: Duration::from_secs(1),
                        },
                        &cancel,
                    )
                    .await?;
                return Ok(ToolOutput {
                    content: answer,
                    success: true,
                    media: Vec::new(),
                });
            }
            "ask" | "ask_expire" | "ask_long" => {
                let time = match request.call.arguments["mode"].as_str() {
                    Some("ask_long") => Duration::from_secs(86_401),
                    Some("ask") => Duration::from_secs(10),
                    _ => Duration::ZERO,
                };
                match request.feedback.ask(Ask {
                    tool_call_id: request.call.id.clone(), questions: vec![object(json!({"id":"answer", "header":"Answer", "question":"Continue?", "multiSelect":false, "options":[]}))], timeout: time,
                }, &cancel).await {
                    Ok(answer) if answer == "__wing_ask_cancelled__" => "feedback cancelled".into(),
                    Ok(answer) => answer,
                    Err(error) if error.kind == ErrorKind::TimedOut => return Ok(ToolOutput { content: error.detail, success: false, media: Vec::new() }),
                    Err(error) => return Err(error),
                }
            }
            "large" => "λ-body".repeat(20_000),
            "huge" => "λ-body".repeat(320_000),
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
            "callback_fanout" => {
                let callbacks = futures_util::future::join_all((0..17).map(|index| {
                    request.events.emit(ToolEvent::Fact {
                        kind: "diff_content".into(),
                        fields: object(json!({
                            "path": format!("file-{index}"), "new_text": index.to_string(),
                            "old_start_line": 1, "new_start_line": 1,
                        })),
                    })
                }))
                .await;
                for result in callbacks {
                    result?;
                }
                "all callbacks confirmed".into()
            }
            "large_media" => {
                let media = (0..17)
                    .map(|index| MediaRef {
                        id: format!("{index}-{}", "i".repeat(256)),
                        mime: "m".repeat(257),
                        bytes: 1,
                        width: 1,
                        height: 1,
                        name: Some("n".repeat(1025)),
                    })
                    .collect();
                return Ok(ToolOutput {
                    content: "all media".into(),
                    success: true,
                    media,
                });
            }
            "batch_gate" => {
                self.entered.notify_one();
                self.batch_gate.cancelled().await;
                request.call.id.clone()
            }
            "wait_cancel" => {
                cancel.cancelled().await;
                return Err(cancelled());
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
    error: Option<bool>,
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
        if pending.error == Some(false) {
            return Err(GatewayError::new(
                ErrorKind::Internal,
                "settlement failed before acknowledgement",
            ));
        }
        pending.dispositions.push(disposition);
        if disposition == SteerDisposition::Retry {
            pending.messages.splice(0..0, self.messages);
        }
        if pending.error == Some(true) {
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
            read_gate: Mutex::new(None),
            additional_faults: AtomicUsize::new(0),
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

    async fn owner_done(&self, payload: &Document) {
        let rows = self.log.all().await;
        let tip = rows.last().unwrap();
        assert_eq!(tip["type"], "turn_result");
        assert_eq!(tip["uuid"], payload["uuid"]);
        let request = context(payload["request_id"].as_str().unwrap());
        let mut done = event_record(&identified(event(&request, "done", Document::new())));
        done.insert("parent_uuid".into(), tip["uuid"].clone());
        done.insert("ts".into(), json!(history::now()));
        self.log
            .append(vec![done], &CancellationToken::new())
            .await
            .unwrap();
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

async fn run_roundtrip(base: Option<&[u8]>) {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("fresh-call", "write")]),
        text("file read and saved"),
        text("continued after reopening"),
    ]);
    if let Some(base) = base {
        tokio::fs::write(&fixture.log.path, base).await.unwrap();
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
    assert_eq!(
        fixture.log.all().await.last().unwrap()["type"],
        "turn_result"
    );
    fixture.owner_done(&payload).await;
    let records = fixture.log.all().await;
    assert_chain(&records);
    assert_eq!(records.last().unwrap()["type"], "done");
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
    assert!(position("assistant_turn") < position("tool_call"));
    assert!(position("diff_content") < position("tool_result_turn"));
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
    fixture.owner_done(&payload).await;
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
    if let Some(base) = base {
        let history = tokio::fs::read(&fixture.log.path).await.unwrap();
        assert!(history.starts_with(base));
        if let Some(out) = std::env::var_os("WING_S4_EVIDENCE") {
            let path = PathBuf::from(out).join("roundtrip.jsonl");
            tokio::fs::write(&path, history).await.unwrap();
            println!("Rust candidate appended history at {}", path.display());
        }
    }
}

#[tokio::test]
async fn full_turn_real_file_and_cold_reopen() {
    run_roundtrip(None).await;
}

#[tokio::test]
async fn base_python_history_roundtrip() {
    run_roundtrip(Some(include_bytes!("fixtures/base-history.jsonl"))).await;
    if let Some(path) = std::env::var_os("WING_S4_BASE_HISTORY") {
        let original = tokio::fs::read(path).await.unwrap();
        run_roundtrip(Some(&original)).await;
    }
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

fn use_real_builtin_tools(fixture: &mut Fixture) {
    let config = Arc::new(Config(object(json!({"steer": true, "retries": 1}))));
    let optional = Arc::new(OptionalPorts {
        path: fixture.temp.path().join("spill.txt"),
        fail_spill: false,
    });
    let tools = crate::tools::new_with_bash_timing(config.clone(), optional.clone()).unwrap();
    fixture.factory = new(AgentDependencies {
        config,
        provider: fixture.provider.clone(),
        tools,
        cache: optional.clone(),
        spills: optional,
    })
    .unwrap();
}

#[tokio::test]
async fn bash_result_counts_approval_time_without_extending_process_timing() {
    let mut fixture = Fixture::new(vec![
        call_script(vec![ContentBlock::ToolUse(ToolCall {
            id: "bash".into(),
            name: "Bash".into(),
            arguments: object(json!({"command": "printf ran > marker", "timeout": 1})),
            arguments_error: None,
        })]),
        text("handled"),
    ]);
    use_real_builtin_tools(&mut fixture);
    let mut policy = settings();
    policy.tool_refs = vec!["Bash".into()];
    policy.yolo = false;
    let mut agent = fixture.open(policy).await;
    let control = agent.control();
    let input = fixture.input("bash-approval");
    let task = tokio::spawn(async move { agent.run_turn(input, CancellationToken::new()).await });
    fixture.bus.wait_for("ask").await;
    let marker = fixture.temp.path().join("marker");
    assert!(!marker.exists());
    assert!(
        !fixture
            .bus
            .kinds()
            .contains(&"tool_execution_timing".into())
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    control
        .answer(
            FeedbackAnswer {
                context: context("approve"),
                tool_call_id: "bash".into(),
                content: "Dangerous command: y".into(),
                origin_session_id: None,
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(settled(task.await.unwrap())["subtype"], "success");
    assert_eq!(tokio::fs::read_to_string(marker).await.unwrap(), "ran");
    let events = fixture.bus.events.lock().unwrap();
    let timings: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "tool_execution_timing")
        .collect();
    assert_eq!(timings.len(), 2);
    assert_eq!(timings[0].fields["timing"]["running"], true);
    let finish = &timings[1].fields["timing"];
    assert_eq!(finish["running"], false);
    assert_eq!(finish["timeout_secs"].as_f64(), Some(1.0));
    let result = events
        .iter()
        .find(|event| event.kind == "tool_call_result")
        .unwrap();
    assert_eq!(result.fields["tool_call_id"], "bash");
    assert_eq!(result.fields["tool_success"], true);
    assert!(
        result.fields["duration_ms"].as_u64().unwrap()
            >= finish["elapsed_ms"].as_u64().unwrap() + 50
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_real_bash_reaps_process_without_an_invented_timing_end() {
    let mut fixture = Fixture::new(vec![call_script(vec![ContentBlock::ToolUse(ToolCall {
        id: "bash-cancel".into(),
        name: "Bash".into(),
        arguments: object(json!({"command": "printf '%s' $$ > pid; exec sleep 30", "timeout": 30})),
        arguments_error: None,
    })])]);
    use_real_builtin_tools(&mut fixture);
    let mut policy = settings();
    policy.tool_refs = vec!["Bash".into()];
    let mut agent = fixture.open(policy).await;
    let input = fixture.input("bash-cancel");
    let cancel = CancellationToken::new();
    let child = cancel.clone();
    let task = tokio::spawn(async move { agent.run_turn(input, child).await });
    fixture.bus.wait_for("tool_execution_timing").await;
    let pid_file = fixture.temp.path().join("pid");
    let pid = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = tokio::fs::read_to_string(&pid_file).await
                && let Ok(pid) = text.parse::<i32>()
            {
                break nix::unistd::Pid::from_raw(pid);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    assert!(matches!(
        task.await.unwrap().unwrap(),
        TurnOutcome::Interrupted
    ));
    assert_eq!(
        nix::sys::signal::kill(pid, None),
        Err(nix::errno::Errno::ESRCH)
    );
    let events = fixture.bus.events.lock().unwrap();
    let clocks: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "tool_execution_timing")
        .collect();
    assert_eq!(clocks.len(), 1);
    assert_eq!(clocks[0].fields["timing"]["running"], true);
    let result = events
        .iter()
        .find(|e| e.kind == "tool_result_turn")
        .unwrap();
    assert_eq!(result.fields["interrupted"], true);
}

#[tokio::test]
async fn real_write_keeps_the_original_fact_error_and_confirmed_file() {
    for fault in [Some(Fault::Rollback), None, Some(Fault::Uncertain)] {
        let mut fixture = Fixture::new(vec![
            call_script(vec![ContentBlock::ToolUse(ToolCall {
                id: "native-write".into(),
                name: "Write".into(),
                arguments: object(json!({"path": "native.txt", "content": "native side effect"})),
                arguments_error: None,
            })]),
            text("recovered"),
        ]);
        use_real_builtin_tools(&mut fixture);
        let mut agent = fixture.open(settings()).await;
        if let Some(fault) = fault {
            *fixture.log.fault.lock().unwrap() = Some(("diff_content", fault));
        } else {
            *fixture.bus.reject.lock().unwrap() = Some("diff_content");
        }
        let outcome = agent
            .run_turn(fixture.input("native-write"), CancellationToken::new())
            .await;
        let path = fixture.temp.path().join("native.txt");
        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            "native side effect"
        );
        let records = fixture.log.all().await;
        let results: Vec<_> = records.iter().filter(|row| row["role"] == "tool").collect();
        let facts = records
            .iter()
            .filter(|row| row.get("type").and_then(Value::as_str) == Some("diff_content"))
            .count();
        if fault == Some(Fault::Uncertain) {
            assert!(matches!(outcome, Err(error) if error.kind == ErrorKind::WriteUncertain));
            assert_eq!(facts, 1);
            assert!(results.is_empty());
            assert!(
                matches!(agent.run_turn(fixture.input("fenced"), CancellationToken::new()).await,
                Err(error) if error.kind == ErrorKind::WriteUncertain)
            );
            continue;
        }
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["tool_call_id"], "native-write");
        assert!(
            results[0]["content"]
                .as_str()
                .unwrap()
                .contains("File change already committed")
        );
        if fault == Some(Fault::Rollback) {
            assert_eq!(settled(outcome)["subtype"], "error_during_execution");
            assert_eq!(facts, 0);
        } else {
            assert!(matches!(outcome, Err(error) if error.kind == ErrorKind::Lagged));
            assert_eq!(facts, 1);
        }
        *fixture.bus.reject.lock().unwrap() = None;
        assert_eq!(
            settled(
                agent
                    .run_turn(fixture.input("real-next"), CancellationToken::new())
                    .await
            )["result"],
            "recovered"
        );
        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            "native side effect"
        );
        assert_eq!(
            fixture
                .log
                .all()
                .await
                .iter()
                .filter(|row| row["role"] == "tool")
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn interruption_waits_for_executor_and_keeps_confirmed_sibling() {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("blocked", "block"), tool("written", "write")]),
        text("after interrupt"),
    ]);
    let mut agent = fixture.open(settings()).await;
    let control = agent.control();
    let cancel = CancellationToken::new();
    let input = fixture.input("interrupted-tool");
    let child = cancel.clone();
    let task = tokio::spawn(async move {
        let result = agent.run_turn(input, child).await;
        (agent, result)
    });
    fixture.tools.hold.notified().await;
    assert_eq!(control.live_snapshot().blocks.len(), 2);
    assert_eq!(control.live_snapshot().attempt, Some(1));
    fixture.bus.wait_for("tool_result_turn").await;
    {
        let events = fixture.bus.events.lock().unwrap();
        let assistant = events
            .iter()
            .position(|event| event.kind == "assistant_turn")
            .unwrap();
        let started = events
            .iter()
            .position(|event| event.kind == "tool_call")
            .unwrap();
        let fast = events
            .iter()
            .position(|event| event.kind == "tool_call_result")
            .unwrap();
        assert!(assistant < started && started < fast);
        assert_eq!(events[fast].fields["tool_call_id"], "written");
        assert_eq!(events[fast + 1].kind, "tool_result_turn");
        assert_eq!(events[fast + 1].fields["tool_use_id"], "written");
    }
    assert!(
        !fixture
            .log
            .all()
            .await
            .iter()
            .any(|row| row["role"] == "tool")
    );
    cancel.cancel();
    fixture.tools.exited.notified().await;
    assert!(!task.is_finished());
    fixture.tools.release.notify_one();
    let (mut agent, result) = task.await.unwrap();
    assert!(matches!(result.unwrap(), TurnOutcome::Interrupted));
    let mut records = fixture.log.all().await;
    assert_chain(&records);
    assert_eq!(
        records
            .iter()
            .filter(|row| row["role"] == "tool")
            .map(|row| row["tool_call_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["blocked", "written"]
    );
    {
        let events = fixture.bus.events.lock().unwrap();
        let results: Vec<_> = events
            .iter()
            .filter(|event| event.kind == "tool_result_turn")
            .collect();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].fields["tool_use_id"], "written");
        assert!(!results[0].fields.contains_key("interrupted"));
        assert_eq!(results[1].fields["tool_use_id"], "blocked");
        assert_eq!(results[1].fields["interrupted"], true);
    }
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
    let mut clipped = completed(
        vec![ContentBlock::Text("saved clipped text".into())],
        "length",
        true,
    );
    clipped.pending_tools.push(ToolDelta {
        id: "unfinished".into(),
        name: "Read".into(),
        args_fragment: "{".into(),
        is_final: false,
    });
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
            vec![clipped],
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
async fn logical_generations_use_the_configured_retry_budget() {
    let scripts = (0..33)
        .map(|_| vec![completed(Vec::new(), "stop", false)])
        .chain(std::iter::once(text("recovered after 33 retries")))
        .collect();
    let fixture = Fixture::policy(scripts, true, 33);
    let mut agent = fixture.open(settings()).await;
    let result = settled(
        agent
            .run_turn(fixture.input("configured-budget"), CancellationToken::new())
            .await,
    );
    assert_eq!(result["result"], "recovered after 33 retries");
    assert_eq!(fixture.provider.requests.lock().unwrap().len(), 34);
    let events = fixture.bus.events.lock().unwrap();
    let notices: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "notice")
        .collect();
    assert_eq!(notices.len(), 33);
    assert_eq!(notices[32].fields["attempt"], 33);
    assert_eq!(notices[32].fields["max_attempts"], 33);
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
        let outcome = agent
            .run_turn(fixture.input("write"), CancellationToken::new())
            .await;
        if fail_storage {
            let result = settled(outcome);
            assert_eq!(result["subtype"], "error_during_execution");
            assert!(
                result["errors"][0]
                    .as_str()
                    .unwrap()
                    .contains("fact could not be saved")
            );
        } else {
            assert!(
                matches!(outcome, Err(error) if error.kind == ErrorKind::Lagged && error.detail.contains("publication failed after fact commit"))
            );
        }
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
async fn rejected_tool_result_publication_does_not_repeat_a_committed_write() {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("written", "write")]),
        text("recovered"),
    ]);
    let mut agent = fixture.open(settings()).await;
    *fixture.bus.reject.lock().unwrap() = Some("tool_call_result");
    let outcome = agent
        .run_turn(fixture.input("write"), CancellationToken::new())
        .await;
    assert!(
        matches!(outcome, Err(error) if error.kind == ErrorKind::Lagged
        && error.detail.contains("tool written result publication failed"))
    );
    assert_eq!(
        tokio::fs::read_to_string(fixture.temp.path().join("written.txt"))
            .await
            .unwrap(),
        "real file output"
    );
    let records = fixture.log.all().await;
    let tool_results: Vec<_> = records.iter().filter(|row| row["role"] == "tool").collect();
    assert_eq!(tool_results.len(), 1);
    assert_eq!(tool_results[0]["tool_call_id"], "written");
    assert_eq!(tool_results[0]["tool_success"], true);
    assert_chain(&records);

    *fixture.bus.reject.lock().unwrap() = None;
    let outcome = agent
        .run_turn(fixture.input("next input"), CancellationToken::new())
        .await;
    assert_eq!(settled(outcome)["result"], "recovered");
    assert_eq!(fixture.tools.invocations.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn invalid_steer_releases_to_the_inbox_without_fencing_history() {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("executed", "failed")]),
        text("next"),
    ]);
    let mut rejected = message("rejected-steer");
    rejected.content.clear();
    fixture.pending.lock().unwrap().messages.push(rejected);
    let mut agent = fixture.open(settings()).await;
    let outcome = settled(
        agent
            .run_turn(fixture.input("start"), CancellationToken::new())
            .await,
    );
    assert_eq!(outcome["subtype"], "error_during_execution");
    assert!(
        outcome["errors"][0]
            .as_str()
            .unwrap()
            .contains("message content or media is required")
    );
    assert!(agent.control().request_snapshot().is_ok());
    let dropped = {
        let mut inbox = fixture.pending.lock().unwrap();
        assert_eq!(inbox.dispositions, [SteerDisposition::Retry]);
        std::mem::take(&mut inbox.messages)
    };
    assert_eq!(dropped[0].context.request_id, "rejected-steer");
    fixture.owner_done(&outcome).await;
    let mut input = fixture.input("rejected-steer");
    input.messages = dropped;
    assert_eq!(
        settled(agent.run_turn(input, CancellationToken::new()).await)["subtype"],
        "error_during_execution"
    );
    assert!(
        fixture
            .bus
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.kind == "user_messages_dropped"
                && event.fields["origin_request_ids"] == json!(["rejected-steer"]))
    );
    assert_eq!(fixture.provider.requests.lock().unwrap().len(), 1);
    let result = settled(
        agent
            .run_turn(fixture.input("fresh"), CancellationToken::new())
            .await,
    );
    assert_eq!(result["result"], "next");
    let records = fixture.log.all().await;
    assert!(records.iter().all(
        |record| record.get("origin_request_id").and_then(Value::as_str) != Some("rejected-steer")
    ));
    assert_chain(&records);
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
        assert_eq!(records[3]["uuid"], payload["uuid"]);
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
    let fixture = Fixture::new(vec![vec![]]);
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
    let pre_cancelled = CancellationToken::new();
    pre_cancelled.cancel();
    assert!(matches!(
        agent.compact(context("compact"), None, pre_cancelled).await,
        Err(error) if error.kind == ErrorKind::Conflict
    ));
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
async fn resource_refresh_prepares_the_prompt_before_the_next_turn() {
    struct Resources(AtomicUsize);

    #[async_trait]
    impl ResourceSource for Resources {
        type Resources = crate::config::Resources;

        async fn load_resources(
            self: Arc<Self>,
            _: Option<std::path::PathBuf>,
            _: Vec<String>,
            _: Vec<String>,
        ) -> Result<Self::Resources> {
            let sample = self.0.load(Ordering::Relaxed);
            if sample == 1 {
                return Err(GatewayError::new(
                    ErrorKind::Overloaded,
                    "resource file exceeded the byte limit",
                ));
            }
            let text = format!("rule generation {sample}");
            let source = crate::boundary::model::CacheSource {
                path: "rules.md".into(),
                mtime: None,
                size: None,
            };
            Ok(crate::config::Resources {
                rules: vec![crate::config::RuleFile {
                    source: source.clone(),
                    content: text.clone(),
                }],
                skills: vec![crate::config::Skill {
                    source,
                    name: "test skill".into(),
                    description: "one skill".into(),
                }],
                rules_prompt: text,
                skills_prompt: "available skills".into(),
                skills_info: String::new(),
            })
        }
    }

    let mut fixture = Fixture::new(vec![text("finished")]);
    let ports = Arc::new(OptionalPorts {
        path: fixture.temp.path().join("spill.txt"),
        fail_spill: false,
    });
    let resources = Arc::new(Resources(AtomicUsize::new(0)));
    fixture.factory = with_resources(
        AgentDependencies {
            config: Arc::new(Config(object(json!({"steer": true, "retries": 1})))),
            provider: fixture.provider.clone(),
            tools: fixture.tools.clone(),
            cache: ports.clone(),
            spills: ports,
        },
        resources.clone(),
    );
    let mut agent = fixture.open(settings()).await;
    let control = agent.control();
    let stop = CancellationToken::new();
    let initial = control.request_snapshot().unwrap();
    assert!(
        matches!(&initial.prefix.messages[0].content, ModelContent::System(text) if text.contains("rule generation 0"))
    );
    resources.0.store(1, Ordering::Relaxed);
    assert_eq!(
        control.refresh_resources(&stop).await.unwrap_err().kind,
        ErrorKind::Overloaded
    );
    resources.0.store(2, Ordering::Relaxed);
    control.refresh_resources(&stop).await.unwrap();
    assert_eq!(
        initial.prefix.cache_parts[2].sha,
        control.request_snapshot().unwrap().prefix.cache_parts[2].sha
    );
    let payload = settled(agent.run_turn(fixture.input("changed"), stop).await);
    assert_eq!(payload["result"], "finished");
    let updated = control.request_snapshot().unwrap();
    assert!(
        matches!(&updated.prefix.messages[0].content, ModelContent::System(text) if text.contains("rule generation 2"))
    );
    assert_ne!(
        initial.prefix.cache_parts[2].sha,
        updated.prefix.cache_parts[2].sha
    );
    assert_eq!(updated.prefix.cache_parts[3].label, "skills:test skill");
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
        "diff_content",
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

#[tokio::test]
async fn uncertain_fact_fences_the_next_turn_after_inflight_tools_settle() {
    let mut calls = vec![tool("write-first", "write")];
    calls.extend((0..17).map(|n| tool(&format!("wait-{n}"), "wait_cancel")));
    let fixture = Fixture::new(vec![call_script(calls)]);
    *fixture.log.fault.lock().unwrap() = Some(("diff_content", Fault::Uncertain));
    let mut agent = fixture.open(settings()).await;
    let input = fixture.input("fence");
    let cancel = CancellationToken::new();
    let child = cancel.clone();
    let task = tokio::spawn(async move {
        let outcome = agent.run_turn(input, child).await;
        (agent, outcome)
    });
    fixture.bus.wait_for("tool_call_result").await;
    cancel.cancel();
    let (mut agent, outcome) = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(outcome, Err(error) if error.kind == ErrorKind::WriteUncertain && error.detail.contains("write-first"))
    );
    assert!(fixture.temp.path().join("written.txt").is_file());
    let started = fixture.tools.invocations.load(Ordering::SeqCst);
    let next = agent
        .run_turn(fixture.input("after-fence"), CancellationToken::new())
        .await;
    assert!(matches!(next, Err(error) if error.kind == ErrorKind::WriteUncertain));
    assert_eq!(fixture.tools.invocations.load(Ordering::SeqCst), started);
    assert_eq!(fixture.provider.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cancellation_during_owner_tail_reload_settles_only_prepared_inputs() {
    let fixture = Fixture::new(vec![text("first"), text("last")]);
    let mut agent = fixture.open(settings()).await;
    let result = settled(
        agent
            .run_turn(fixture.input("first"), CancellationToken::new())
            .await,
    );
    fixture.owner_done(&result).await;
    let previous_done = fixture.log.all().await.last().unwrap()["uuid"].clone();
    let gate = Arc::new(Notify::new());
    *fixture.log.read_gate.lock().unwrap() = Some(gate.clone());
    let cancel = CancellationToken::new();
    let child = cancel.clone();
    let input = fixture.input("preparing");
    let task = tokio::spawn(async move {
        let outcome = agent.run_turn(input, child).await;
        (agent, outcome)
    });
    tokio::time::timeout(Duration::from_secs(5), gate.notified())
        .await
        .unwrap();
    fixture
        .pending
        .lock()
        .unwrap()
        .messages
        .push(message("arrived-during-cancel"));
    cancel.cancel();
    let (mut agent, outcome) = task.await.unwrap();
    assert!(matches!(outcome.unwrap(), TurnOutcome::Interrupted));
    assert_eq!(
        fixture.pending.lock().unwrap().messages[0]
            .context
            .request_id,
        "arrived-during-cancel"
    );
    let dropped = fixture
        .bus
        .events
        .lock()
        .unwrap()
        .iter()
        .find(|event| event.kind == "user_messages_dropped")
        .unwrap()
        .fields["origin_request_ids"]
        .clone();
    assert_eq!(dropped, json!(["preparing"]));
    assert_eq!(
        settled(
            agent
                .run_turn(fixture.input("fresh"), CancellationToken::new())
                .await
        )["result"],
        "last"
    );
    let rows = fixture.log.all().await;
    assert_chain(&rows);
    assert_eq!(rows[6]["parent_uuid"], previous_done);
}

#[tokio::test]
async fn lost_steer_acknowledgement_fences_committed_and_retried_ids() {
    for after_ack in [false, true] {
        for rejected_append in [false, true] {
            let fixture = Fixture::new(vec![call_script(vec![tool("first", "failed")])]);
            {
                let mut pending = fixture.pending.lock().unwrap();
                pending.messages.push(message("late-ack"));
                pending.error = Some(after_ack);
            }
            if rejected_append {
                *fixture.log.fault.lock().unwrap() = Some(("late-ack", Fault::Rollback));
            }
            let mut agent = fixture.open(settings()).await;
            let outcome = agent
                .run_turn(fixture.input("start"), CancellationToken::new())
                .await;
            assert!(
                matches!(outcome, Err(error) if error.kind == ErrorKind::WriteUncertain && error.detail.contains("reservation could not be confirmed"))
            );
            assert!(agent.control().request_snapshot().is_err());
            let rows = fixture.log.all().await;
            assert_eq!(
                rows.iter()
                    .filter(|r| r
                        .get("origin_request_id")
                        .is_some_and(|id| id == "late-ack"))
                    .count(),
                usize::from(!rejected_append)
            );
            assert_eq!(
                fixture.pending.lock().unwrap().dispositions.len(),
                usize::from(after_ack)
            );
        }
    }
}

#[tokio::test]
async fn ask_settlement_rollback_reports_the_accepted_answer_once() {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("ask-report", "ask")]),
        text("answer applied"),
    ]);
    *fixture.log.fault.lock().unwrap() = Some(("ask_settled", Fault::Rollback));
    fixture.log.additional_faults.store(1, Ordering::SeqCst);
    let mut agent = fixture.open(settings()).await;
    let control = agent.control();
    let input = fixture.input("ask-report");
    let task = tokio::spawn(async move { agent.run_turn(input, CancellationToken::new()).await });
    fixture.bus.wait_for("ask").await;
    control
        .answer(
            FeedbackAnswer {
                context: context("reply"),
                tool_call_id: "ask-report".into(),
                content: "yes".into(),
                origin_session_id: None,
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(settled(task.await.unwrap())["subtype"], "success");
    let rows = fixture.log.all().await;
    assert!(
        !rows
            .iter()
            .any(|r| r.get("type").is_some_and(|kind| kind == "ask_settled"))
    );
    assert!(
        rows.iter()
            .any(|r| r["role"] == "tool" && r["content"] == "yes")
    );
    let events = fixture.bus.events.lock().unwrap();
    assert!(
        events
            .iter()
            .all(|event| event.kind != "tool_execution_timing")
    );
    let reports = events
        .iter()
        .filter(|event| event.kind == "ask_settled")
        .collect::<Vec<_>>();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].fields["answer"], "yes");
    assert_eq!(reports[0].fields["tool_call_id"], "ask-report");
    assert!(reports[0].uuid.is_none());
}

#[tokio::test]
async fn committed_input_broadcast_rejection_exits_for_resync() {
    let fixture = Fixture::new(vec![]);
    *fixture.bus.reject.lock().unwrap() = Some("user_message_committed");
    let mut agent = fixture.open(settings()).await;
    assert!(
        matches!(agent.run_turn(fixture.input("rejected-live"), CancellationToken::new()).await,
        Err(error) if error.kind == ErrorKind::Lagged && error.detail.contains("refresh session history"))
    );
    assert_eq!(
        fixture
            .log
            .all()
            .await
            .iter()
            .filter(|row| row["role"] == "user")
            .count(),
        1
    );
    assert!(fixture.bus.kinds().contains(&"notice".into()));
    assert!(fixture.provider.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn visible_abandoned_attempt_never_mixes_a_second_live_draft() {
    let fixture = Fixture::new(vec![vec![
        Step::frame(ModelFrame::AttemptStarted(1)),
        Step::frame(ModelFrame::Text("abandoned".into())),
        Step::frame(ModelFrame::AttemptStarted(2)),
        Step::frame(ModelFrame::Text("must-not-leak".into())),
    ]]);
    let mut agent = fixture.open(settings()).await;
    let result = settled(
        agent
            .run_turn(fixture.input("retry-live"), CancellationToken::new())
            .await,
    );
    assert_eq!(result["subtype"], "error_during_execution");
    assert!(
        result["errors"][0]
            .as_str()
            .unwrap()
            .contains("session refresh")
    );
    assert_eq!(
        fixture
            .bus
            .kinds()
            .iter()
            .filter(|kind| *kind == "text")
            .count(),
        1
    );
    assert!(
        !fixture
            .log
            .all()
            .await
            .iter()
            .any(|record| record["role"] == "assistant")
    );
}

#[tokio::test]
async fn rolled_back_tool_pair_retries_storage_without_reexecuting_tool() {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("pair", "write")]),
        text("commit seen"),
    ]);
    *fixture.log.fault.lock().unwrap() = Some(("assistant", Fault::Rollback));
    let mut agent = fixture.open(settings()).await;
    let result = settled(
        agent
            .run_turn(fixture.input("pair-write"), CancellationToken::new())
            .await,
    );
    assert_eq!(result["result"], "commit seen");
    assert_eq!(fixture.tools.invocations.load(Ordering::SeqCst), 1);
    let rows = fixture.log.all().await;
    assert_eq!(rows.iter().filter(|r| r["role"] == "tool").count(), 1);
    assert_chain(&rows);
    fixture.owner_done(&result).await;
    let snapshot = fixture
        .open(settings())
        .await
        .control()
        .request_snapshot()
        .unwrap();
    assert!(snapshot.prefix.messages.iter().any(|message| matches!(&message.content, ModelContent::Tool { tool_call_id, text, .. } if tool_call_id == "pair" && text == "real file output")));
}

#[tokio::test]
async fn interrupt_persists_the_complete_authoritative_large_snapshot() {
    let mut step = Step::frame(ModelFrame::Text("small chunk".into()));
    step.blocks = vec![ContentBlock::Text("x".repeat(16 * 1024 * 1024 + 1))];
    let mut hold = Step::frame(ModelFrame::Text("unreachable".into()));
    hold.hold = true;
    let fixture = Fixture::new(vec![vec![step, hold]]);
    let mut agent = fixture.open(settings()).await;
    let cancel = CancellationToken::new();
    let child = cancel.clone();
    let input = fixture.input("large-partial");
    let task = tokio::spawn(async move { agent.run_turn(input, child).await });
    fixture.bus.wait_for("text").await;
    cancel.cancel();
    let outcome = task.await.unwrap();
    assert!(matches!(outcome.unwrap(), TurnOutcome::Interrupted));
    let rows = fixture.log.all().await;
    let assistant = rows.iter().find(|row| row["role"] == "assistant").unwrap();
    assert!(
        assistant["content_blocks"][0]["text"].as_str() == Some(&"x".repeat(16 * 1024 * 1024 + 1))
    );
    assert_chain(&rows);
}

#[tokio::test]
async fn prompt_resource_errors_do_not_replace_a_running_snapshot() {
    let fixture = Fixture::new(vec![]);
    let mut agent = fixture.open(settings()).await;
    let mut settings = settings();
    settings.workspace = Some(fixture.temp.path().to_owned());
    settings.rule_patterns = vec!["[invalid".into()];
    let token = CancellationToken::new();
    assert!(
        matches!(agent.configure(settings.clone(), &token).await, Err(error) if error.kind == ErrorKind::InvalidInput)
    );
    tokio::fs::write(fixture.temp.path().join("bad.md"), b"\xff")
        .await
        .unwrap();
    settings.rule_patterns = vec!["bad.md".into()];
    assert!(
        matches!(agent.configure(settings.clone(), &token).await, Err(error) if error.kind == ErrorKind::Unavailable)
    );
    let snapshot = agent.control().request_snapshot().unwrap();
    assert!(
        matches!(&snapshot.prefix.messages[0].content, ModelContent::System(text) if text == "system\n\nappend")
    );
    settings.rule_patterns.clear();
    let system = "x".repeat(4 * 1024 * 1024 + 1);
    settings.system_prompt.clone_from(&system);
    agent.configure(settings, &token).await.unwrap();
    let installed = agent.control().request_snapshot().unwrap();
    assert!(
        matches!(&installed.prefix.messages[0].content, ModelContent::System(text) if text.strip_suffix("\n\nappend") == Some(&system))
    );
}

#[tokio::test]
async fn ordinary_turn_reloads_external_done_before_linking_the_next_user() {
    let fixture = Fixture::new(vec![text("one"), text("two")]);
    let mut agent = fixture.open(settings()).await;
    let first = settled(
        agent
            .run_turn(fixture.input("one"), CancellationToken::new())
            .await,
    );
    fixture.owner_done(&first).await;
    let first_tip = fixture.log.all().await.last().unwrap()["uuid"].clone();
    let second = settled(
        agent
            .run_turn(fixture.input("two"), CancellationToken::new())
            .await,
    );
    fixture.owner_done(&second).await;
    let rows = fixture.log.all().await;
    assert_chain(&rows);
    assert_eq!(rows[6]["parent_uuid"], first_tip);
    assert_eq!(
        rows.iter()
            .filter(|r| r.get("type").is_some_and(|kind| kind == "done"))
            .count(),
        2
    );
}

#[test]
fn history_event_validation_requires_base_fields_before_a_node_can_be_linked() {
    let cases = [
        (
            "diff_content",
            "path",
            json!({"path":"a","new_text":"x","tool_call_id":"call","old_start_line":1,"new_start_line":1}),
        ),
        (
            "interrupted",
            "dropped_request_ids",
            json!({"dropped_request_ids":[]}),
        ),
        (
            "compact_done",
            "original_tokens",
            json!({"original_tokens":12,"compressed_tokens":2}),
        ),
        ("text", "content", json!({"content":"delta"})),
        (
            "user_message_queued",
            "media",
            json!({"origin_request_id":"req","media":[],"content":"x"}),
        ),
        (
            "user_message_committed",
            "message_uuid",
            json!({"message_uuid":"u","origin_request_ids":[],"content":"x","media":[]}),
        ),
        (
            "user_messages_dropped",
            "origin_request_ids",
            json!({"origin_request_ids":[]}),
        ),
        (
            "tool_call_stream",
            "tool_call_id",
            json!({"tool_call_id":"call","tool_name":"Read"}),
        ),
        (
            "tool_call",
            "tool_args",
            json!({"tool_call_id":"call","tool_name":"Read","tool_args":{}}),
        ),
        (
            "tool_call_result",
            "tool_success",
            json!({"tool_call_id":"call","tool_name":"Read","tool_args":{},"tool_result":"x","tool_success":true,"tool_media":[]}),
        ),
        (
            "tool_execution_timing",
            "timing",
            json!({"tool_call_id":"call","timing":{"elapsed_ms":1,"running":true}}),
        ),
        (
            "tool_result_turn",
            "tool_use_id",
            json!({"tool_use_id":"call","tool_name":"Read","content":"x"}),
        ),
        (
            "assistant_turn",
            "content_blocks",
            json!({"content_blocks":[]}),
        ),
        (
            "llm_call_metrics",
            "prompt_tokens",
            json!({"prompt_tokens":1,"completion_tokens":2,"cached_tokens":0,"first_chunk_rt_ms":0.2,"tokens_per_sec":1.0}),
        ),
        (
            "context_stats",
            "total_tokens",
            json!({"message_count":4,"total_tokens":8}),
        ),
        ("branch_targets", "targets", json!({"targets":[]})),
        (
            "session_history_refreshed",
            "status",
            json!({"session_id":"sid","pending_user_messages":[],"status":"idle"}),
        ),
        ("aside_delta", "kind", json!({"kind":"text"})),
        (
            "ask_settled",
            "state",
            json!({"questions":[],"state":"cancelled"}),
        ),
    ];
    for (kind, field, fields) in cases {
        let mut record = event_record(&identified(event(
            &context("checking"),
            kind,
            object(fields),
        )));
        assert!(history::valid_event(&record), "{kind}");
        record.shift_remove(field);
        assert!(!history::valid_event(&record), "{kind}.{field}");
    }
}

#[tokio::test]
async fn tool_ports_reject_invalid_fact_kind_and_cross_call_ask() {
    for mode in ["bad_event", "bad_ask"] {
        let fixture = Fixture::new(vec![call_script(vec![tool("gated", mode)])]);
        let mut agent = fixture.open(settings()).await;
        let payload = settled(
            agent
                .run_turn(fixture.input("guard"), CancellationToken::new())
                .await,
        );
        assert_eq!(payload["subtype"], "error_during_execution");
        assert!(!fixture.bus.kinds().contains(&"ask".into()));
        assert!(!fixture.bus.kinds().contains(&"done".into()));
    }
}

#[tokio::test]
async fn ask_cancel_sentinel_is_distinct_from_interrupt_and_never_persisted() {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("cancel-ask", "ask")]),
        text("cancel acknowledged"),
    ]);
    let mut agent = fixture.open(settings()).await;
    let control = agent.control();
    let child = fixture.input("asking");
    let task = tokio::spawn(async move { agent.run_turn(child, CancellationToken::new()).await });
    fixture.bus.wait_for("ask").await;
    let answer = || FeedbackAnswer {
        context: context("answer"),
        tool_call_id: "cancel-ask".into(),
        content: "__wing_ask_cancelled__".into(),
        origin_session_id: None,
    };
    let token = CancellationToken::new();
    token.cancel();
    assert!(
        matches!(control.answer(answer(), &token).await, Err(error) if error.kind == ErrorKind::Cancelled)
    );
    control
        .answer(answer(), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        settled(task.await.unwrap())["result"],
        "cancel acknowledged"
    );
    let rows = fixture.log.all().await;
    let report = rows
        .iter()
        .find(|r| r.get("type").is_some_and(|kind| kind == "ask_settled"))
        .unwrap();
    assert_eq!(report["state"], "cancelled");
    assert!(!report.contains_key("answer"));
}

#[tokio::test]
async fn empty_tool_budget_and_full_context_are_safe_terminal_errors() {
    for reason in ["rounds", "context"] {
        let fixture = Fixture::new(vec![]);
        let mut settings = settings();
        if reason == "rounds" {
            settings.max_turns = Some(0);
        } else {
            settings.model.context_window_tokens = 1;
        }
        let mut agent = fixture.open(settings).await;
        let payload = settled(
            agent
                .run_turn(fixture.input(reason), CancellationToken::new())
                .await,
        );
        assert_eq!(
            payload["subtype"],
            if reason == "rounds" {
                "error_max_turns"
            } else {
                "error_during_execution"
            }
        );
        assert_eq!(payload["num_turns"], 0);
        assert!(fixture.provider.requests.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn ask_and_ask_settled_publication_failures_keep_durable_rows() {
    for rejected in ["ask", "ask_settled"] {
        let fixture = Fixture::new(vec![call_script(vec![tool("ask-broadcast", "ask")])]);
        *fixture.bus.reject.lock().unwrap() = Some(rejected);
        let mut agent = fixture.open(settings()).await;
        let control = agent.control();
        let input = fixture.input("ask-events");
        let task =
            tokio::spawn(async move { agent.run_turn(input, CancellationToken::new()).await });
        if rejected == "ask_settled" {
            fixture.bus.wait_for("ask").await;
            control
                .answer(
                    FeedbackAnswer {
                        context: context("answer"),
                        tool_call_id: "ask-broadcast".into(),
                        content: "yes".into(),
                        origin_session_id: None,
                    },
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
        }
        let outcome = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, Err(error) if error.kind == ErrorKind::Lagged));
        let rows = fixture.log.all().await;
        assert_eq!(
            rows.iter()
                .filter(|r| r.get("type").is_some_and(|kind| kind == "ask_settled"))
                .count(),
            1
        );
        let report = rows
            .iter()
            .find(|r| r.get("type").is_some_and(|kind| kind == "ask_settled"))
            .unwrap();
        assert_eq!(
            report["state"],
            if rejected == "ask" {
                "interrupted"
            } else {
                "answered"
            }
        );
    }
}

#[tokio::test]
async fn strict_tool_schema_rejects_an_unknown_argument() {
    let mut strict = tool("strict", "write");
    if let ContentBlock::ToolUse(call) = &mut strict {
        call.arguments.insert("not_allowed".into(), json!(true));
    }
    let fixture = Fixture::new(vec![call_script(vec![strict]), text("handled")]);
    let mut agent = fixture.open(settings()).await;
    assert_eq!(
        settled(
            agent
                .run_turn(fixture.input("strict"), CancellationToken::new())
                .await
        )["result"],
        "handled"
    );
    assert_eq!(fixture.tools.invocations.load(Ordering::SeqCst), 0);
    assert!(
        fixture.log.all().await[4]["content"]
            .as_str()
            .unwrap()
            .contains("Unknown argument")
    );
}

#[tokio::test]
async fn malformed_duplicate_and_missing_skills_have_stable_prompt_projection() {
    let fixture = Fixture::new(vec![]);
    let root = fixture.temp.path();
    for (path, content) in [
        ("a.md", "---\nname: kept\ndescription: accepted\n---\n"),
        ("b.md", "---\nname: kept\ndescription: duplicate\n---\n"),
        ("c.md", "---\nname: missing-description\n---\n"),
        ("d.md", "missing front matter"),
    ] {
        tokio::fs::write(root.join(path), content).await.unwrap();
    }
    tokio::fs::create_dir(root.join("e.md")).await.unwrap();
    let mut settings = settings();
    settings.skill_patterns = vec!["*.md".into()];
    let agent = fixture.open(settings).await;
    let snapshot = agent.control().request_snapshot().unwrap();
    assert_eq!(snapshot.prefix.cache_parts.len(), 3);
    assert!(
        matches!(&snapshot.prefix.messages[0].content, ModelContent::System(text) if text.contains("kept\naccepted") && !text.contains("duplicate") && !text.contains("missing"))
    );
}

#[tokio::test]
async fn failed_provider_cache_report_still_keeps_assistant_result() {
    let mut body = completed(vec![ContentBlock::Text("answer".into())], "refusal", false);
    if let Ok(ModelFrame::Completed { cache_parts, .. }) = &mut body.frame {
        cache_parts.push(crate::boundary::model::CachePart {
            label: "error".into(),
            sha: "dummy".into(),
            chars: 3,
            source: None,
        });
    }
    let fixture = Fixture::new(vec![vec![body]]);
    let mut agent = fixture.open(settings()).await;
    let payload = settled(
        agent
            .run_turn(fixture.input("cache-error"), CancellationToken::new())
            .await,
    );
    assert_eq!(payload["result"], "answer");
    let events = fixture.bus.events.lock().unwrap();
    let notices: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "notice")
        .collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(
        notices[0].fields["message"],
        "Main model cache observation could not be recorded."
    );
    assert!(!events.iter().any(|event| event.kind == "error"));

    assert_eq!(
        events
            .iter()
            .find(|event| event.kind == "assistant_turn")
            .unwrap()
            .fields["stop_reason"],
        "refusal"
    );
    assert_eq!(
        events
            .iter()
            .find(|event| event.kind == "llm_call_metrics")
            .unwrap()
            .fields["cache_verdict"],
        ""
    );
}

#[tokio::test]
async fn signed_thinking_and_compact_usage_boundary_survive_reopen() {
    let fixture = Fixture::new(vec![vec![completed(
        vec![
            ContentBlock::Thinking {
                text: "reasoning".into(),
                signature: Some("opaque signature".into()),
                redacted: false,
            },
            ContentBlock::Thinking {
                text: String::new(),
                signature: Some("opaque redacted".into()),
                redacted: true,
            },
            ContentBlock::Text("finish".into()),
        ],
        "stop_sequence",
        false,
    )]]);
    let mut persisted = history::message_record(
        "user",
        object(json!({"content": "summary", "sender": "compaction"})),
    );
    persisted.insert("usage_boundary_uuid".into(), persisted["uuid"].clone());
    fixture
        .log
        .append(vec![persisted], &CancellationToken::new())
        .await
        .unwrap();
    let mut agent = fixture.open(settings()).await;
    assert_eq!(
        settled(
            agent
                .run_turn(fixture.input("reasoning"), CancellationToken::new())
                .await
        )["subtype"],
        "success"
    );
    let mut agent = fixture.open(settings()).await;
    let request = agent.control().request_snapshot().unwrap();
    assert!(request.prefix.messages.iter().any(|message| matches!(&message.content, ModelContent::Assistant(blocks) if matches!(&blocks[1], ContentBlock::Thinking { signature, redacted: true, .. } if signature.as_deref() == Some("opaque redacted")))));
    assert!(matches!(
        agent
            .run_turn(fixture.input("pre-cancelled"), {
                let token = CancellationToken::new();
                token.cancel();
                token
            })
            .await
            .unwrap(),
        TurnOutcome::Interrupted
    ));
}

#[tokio::test]
async fn large_tool_output_keeps_full_live_events_and_python_spill_preview() {
    let fixture = Fixture::new(vec![
        call_script(vec![tool("huge-file", "huge")]),
        text("done"),
    ]);
    let mut agent = fixture.open(settings()).await;
    assert_eq!(
        settled(
            agent
                .run_turn(fixture.input("huge"), CancellationToken::new())
                .await
        )["subtype"],
        "success"
    );
    let rows = fixture.log.all().await;
    let record = rows[4]["content"].as_str().unwrap();
    let events = fixture.bus.events.lock().unwrap();
    let receipt = events
        .iter()
        .find(|event| event.kind == "tool_call_result")
        .unwrap();
    assert!(receipt.fields["tool_result"].as_str() == Some(&"λ-body".repeat(320_000)));
    assert_eq!(
        std::fs::metadata(fixture.temp.path().join("spill.txt"))
            .unwrap()
            .len(),
        2_240_000
    );
    assert!(record.contains("... [truncated"));
}

#[tokio::test]
async fn compact_boundary_on_another_branch_cannot_replace_confirmed_history() {
    let fixture = Fixture::new(vec![]);
    let agent = fixture.open(settings()).await;
    let mut prior = message_record("user", object(json!({"content": "confirmed"})));
    prior.insert("uuid".into(), json!("old"));
    let mut candidate = message_record(
        "user",
        object(json!({
            "sender": "compaction",
            "content": "[Compact] incomplete",
            "unzip_last_uuid": "old",
            "usage_boundary_uuid": "old",
        })),
    );
    candidate.insert("uuid".into(), json!("195e87f8-23f4-544e-9f72-69e0cdb4b13e"));
    let cancel = CancellationToken::new();
    fixture
        .log
        .append(vec![prior, candidate], &cancel)
        .await
        .unwrap();
    agent.close().await.unwrap();
    let reopened = fixture.open(settings()).await;
    let snapshot = reopened.control().request_snapshot().unwrap();
    assert_eq!(snapshot.prefix.messages.len(), 2);
    assert_eq!(snapshot.prefix.messages[1].uuid.as_deref(), Some("old"));
}

#[tokio::test]
async fn history_cycle_is_visible_and_a_bad_topology_cannot_become_tip() {
    let fixture = Fixture::new(vec![]);
    let mut bad = history::message_record("user", object(json!({"content": "bad"})));
    bad.insert("parent_uuid".into(), json!(["invalid"]));
    let mut orphan = history::message_record("user", object(json!({"content": "orphan"})));
    orphan.insert("parent_uuid".into(), json!("missing"));
    fixture
        .log
        .append(vec![orphan.clone(), bad], &CancellationToken::new())
        .await
        .unwrap();
    let agent = fixture.open(settings()).await;
    let messages = agent.control().request_snapshot().unwrap().prefix.messages;
    assert!(
        matches!(&messages.last().unwrap().content, ModelContent::User { text, .. } if text == "orphan")
    );
    orphan.insert("parent_uuid".into(), orphan["uuid"].clone());
    fixture
        .log
        .append(vec![orphan], &CancellationToken::new())
        .await
        .unwrap();
    let outcome = fixture
        .factory
        .open(
            AgentSession {
                session_id: SID.into(),
                settings: settings(),
                history: fixture.log.clone(),
                files: Arc::new(Files(fixture.temp.path().to_owned())),
                events: fixture.bus.clone(),
                memory: None,
            },
            &CancellationToken::new(),
        )
        .await;
    assert!(matches!(outcome, Err(error) if error.kind == ErrorKind::HistoryChanged));
}

#[tokio::test]
async fn uncertain_conclusion_invalidates_request_snapshot() {
    let fixture = Fixture::new(vec![text("last")]);
    *fixture.log.fault.lock().unwrap() = Some(("turn_result", Fault::Uncertain));
    let mut agent = fixture.open(settings()).await;
    assert!(
        matches!(agent.run_turn(fixture.input("fault"), CancellationToken::new()).await, Err(error) if error.kind == ErrorKind::WriteUncertain)
    );
    assert!(agent.control().request_snapshot().is_err());
    assert_eq!(
        fixture.log.all().await.last().unwrap()["type"],
        "turn_result"
    );
}

#[path = "compact/tests.rs"]
mod compaction;

#[tokio::test]
async fn model_batch_todos_follow_model_order_through_the_composite_executor() {
    let mut fixture = Fixture::new(vec![
        call_script(
            (0..64)
                .map(|index| {
                    let status = if index % 2 == 0 {
                        "pending"
                    } else {
                        "completed"
                    };
                    let todos: Vec<_> = (0..3)
                        .map(|n| json!({"content": n.to_string(), "status": status}))
                        .collect();
                    ContentBlock::ToolUse(ToolCall {
                        id: format!("item-{}", 1000 - index),
                        name: "TodoWrite".into(),
                        arguments: object(json!({"todos": todos})),
                        arguments_error: None,
                    })
                })
                .collect(),
        ),
        text("todos confirmed"),
    ]);
    use_real_builtin_tools(&mut fixture);
    let mut settings = settings();
    settings.tool_refs = vec!["TodoWrite".into()];
    let mut agent = fixture.open(settings).await;
    let result = settled(
        agent
            .run_turn(fixture.input("todo-model-order"), CancellationToken::new())
            .await,
    );
    assert_eq!(result["result"], "todos confirmed");
    fixture.owner_done(&result).await;
    let rows = fixture.log.all().await;
    assert_chain(&rows);
    let tools: Vec<_> = rows.iter().filter(|row| row["role"] == "tool").collect();
    assert_eq!(tools.len(), 64);
    let events = fixture.bus.events.lock().unwrap();
    let live: std::collections::HashMap<_, _> = events
        .iter()
        .filter(|event| event.kind == "tool_call_result")
        .map(|event| {
            (
                event.fields["tool_call_id"].as_str().unwrap(),
                &event.fields["tool_result"],
            )
        })
        .collect();
    assert_eq!(live.len(), tools.len());
    for (index, row) in tools.into_iter().enumerate() {
        let id = format!("item-{}", 1000 - index);
        assert_eq!(row["tool_call_id"], id);
        assert_eq!(row["tool_success"], true);
        assert_eq!(
            row["content"].as_str().unwrap().contains("marked 3 tasks"),
            index % 2 == 1
        );
        assert_eq!(live[id.as_str()], &row["content"]);
    }
}

#[tokio::test]
async fn unencodable_generated_arguments_allow_the_tool_effect_but_do_not_confirm_a_pair() {
    let mut tree = json!(42);
    for _ in 0..1_100 {
        tree = Value::Array(vec![tree]);
    }
    let mut arguments = object(json!({"path":"effect", "content":"committed before history"}));
    arguments.insert("metadata".into(), tree);
    let mut fixture = Fixture::new(vec![
        call_script(vec![ContentBlock::ToolUse(ToolCall {
            id: "deep-write".into(),
            name: "Write".into(),
            arguments,
            arguments_error: None,
        })]),
        text("subsequent turn works"),
    ]);
    use_real_builtin_tools(&mut fixture);
    let mut policy = settings();
    policy.tool_refs = vec!["Write".into()];
    let mut agent = fixture.open(policy).await;
    let result = settled(
        agent
            .run_turn(fixture.input("too-deep-to-store"), CancellationToken::new())
            .await,
    );
    assert_eq!(result["subtype"], "error_during_execution");
    assert!(
        result["errors"][0]
            .as_str()
            .unwrap()
            .contains("arguments serialization depth")
    );
    assert_eq!(
        std::fs::read_to_string(fixture.temp.path().join("effect")).unwrap(),
        "committed before history"
    );
    let records = fixture.log.all().await;
    assert_chain(&records);
    assert!(
        !records
            .iter()
            .any(|row| matches!(row["role"].as_str(), Some("assistant" | "tool")))
    );
    fixture.owner_done(&result).await;
    let next = settled(
        agent
            .run_turn(fixture.input("recovered"), CancellationToken::new())
            .await,
    );
    assert_eq!(next["result"], "subsequent turn works");
    assert_eq!(next["subtype"], "success");
}
