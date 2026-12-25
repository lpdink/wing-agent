use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::{
    io::AsyncWriteExt,
    sync::{Notify, oneshot},
};

use crate::boundary::{
    CancellationToken, Document, ErrorKind, Result, ResultStream, Shutdown,
    agent::{
        Agent, AgentControl, AgentFactory, AgentRequestSnapshot, AgentSession, AgentSettings,
        AsideRequest, FeedbackAnswer, SteerDisposition, TurnInput, TurnOutcome,
    },
    config::{
        AgentTemplate, ConfigSnapshot, ConfigSource, ModelBinding, Paths, ProviderConfig,
        ProviderProtocol,
    },
    event::{Audience, EventSink, EventSubscription},
    message::{InboundMessage, RequestContext},
    model::RequestSnapshot,
    provider::{CacheLedger, CacheObservation, StreamSnapshot},
    services::{WakeEvents, WakeSessionState, WakeSessions, WakeSignal},
    session::{SessionDependencies, SessionPort, SessionStatus, SessionSubscription},
    storage::{
        ArchiveBudget, FileRef, HistoryLog, MediaReader, SessionFiles, SessionStore, StorageArea,
        StoredSession, StoredSummary,
    },
};
use crate::session::api::{CreateSession, SessionHttp, SessionListFilter};

use super::{
    Sessions, error,
    history::event_record,
    live::event,
    metadata::{object, str_field, title_line},
    new,
};

fn io(err: std::io::Error) -> crate::boundary::GatewayError {
    error(ErrorKind::Unavailable, err.to_string())
}

#[derive(Default)]
struct Faults {
    fail_save: Mutex<Option<String>>,
    uncertain_save: AtomicBool,
    fail_aux: AtomicBool,
    fail_append: AtomicBool,
    fail_done: AtomicBool,
    unknown_done: AtomicBool,
    commit_then_uncertain: AtomicBool,
    fail_interrupted: AtomicBool,
    slow_append: Mutex<Option<String>>,
    open_gates: GateMap,
    record_gates: GateMap,
    slow_save: Mutex<Option<String>>,
    slow_archive: AtomicBool,
    entered: Notify,
    release: Notify,
}

type GateMap = Mutex<std::collections::HashMap<String, TestGate>>;

struct TestGate {
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<Result<()>>,
}

impl TestGate {
    async fn hold(gates: &GateMap, id: &str, cancel: &CancellationToken) -> Result<()> {
        let gate = gates.lock().unwrap().remove(id);
        if let Some(Self { entered, release }) = gate {
            entered.send(()).unwrap();
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(error(ErrorKind::Cancelled, "held operation cancelled")),
                result = release => result.unwrap()?,
            }
        }
        Ok(())
    }

    fn install(gates: &GateMap, id: &str) -> (oneshot::Receiver<()>, oneshot::Sender<Result<()>>) {
        let (entered, reached) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        gates.lock().unwrap().insert(
            id.into(),
            Self {
                entered,
                release: wait,
            },
        );
        (reached, release)
    }
}

struct Files(PathBuf);

#[async_trait]
impl MediaReader for Files {
    async fn read(&self, id: &str, _: &CancellationToken) -> Result<Option<Bytes>> {
        match tokio::fs::read(self.0.join("media").join(id)).await {
            Ok(bytes) => Ok(Some(bytes.into())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(io(err)),
        }
    }
    async fn path(&self, id: &str, cancel: &CancellationToken) -> Result<Option<PathBuf>> {
        Ok(self
            .read(id, cancel)
            .await?
            .map(|_| self.0.join("media").join(id)))
    }
}

#[async_trait]
impl SessionFiles for Files {
    async fn media_exists(&self, id: &str, cancel: &CancellationToken) -> Result<bool> {
        Ok(self.read(id, cancel).await?.is_some())
    }
    async fn write_media(&self, id: &str, bytes: Bytes, _: &CancellationToken) -> Result<()> {
        let p = self.0.join("media");
        tokio::fs::create_dir_all(&p).await.map_err(io)?;
        tokio::fs::write(p.join(id), bytes).await.map_err(io)
    }
    async fn write_file(&self, name: &str, bytes: Bytes, _: &CancellationToken) -> Result<FileRef> {
        let path = self.0.join(name);
        tokio::fs::write(&path, &bytes).await.map_err(io)?;
        Ok(FileRef {
            name: name.into(),
            path: Some(path),
            bytes: bytes.len() as u64,
        })
    }
}

struct DiskLog {
    dir: PathBuf,
    faults: Arc<Faults>,
    sealed: AtomicBool,
}

#[async_trait]
impl HistoryLog for DiskLog {
    async fn records(
        &self,
        cancel: CancellationToken,
    ) -> Result<ResultStream<crate::boundary::storage::HistoryRecord>> {
        let id = self.dir.file_name().unwrap().to_str().unwrap();
        TestGate::hold(&self.faults.record_gates, id, &cancel).await?;
        let content = match tokio::fs::read_to_string(self.dir.join("history.jsonl")).await {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => return Err(io(err)),
        };
        let records: Vec<_> = content
            .lines()
            .map(|line| {
                serde_json::from_str::<Document>(line)
                    .map(Into::into)
                    .map_err(|e| error(ErrorKind::Internal, e.to_string()))
            })
            .collect();
        Ok(Box::pin(futures_util::stream::iter(records)))
    }
    async fn append_records(
        &self,
        records: Vec<crate::boundary::storage::HistoryRecord>,
        _: &CancellationToken,
    ) -> Result<()> {
        if self.sealed.load(Ordering::Relaxed) {
            return Err(error(ErrorKind::Conflict, "sealed test log"));
        }
        if records.is_empty() {
            return Ok(());
        }
        if self.faults.fail_append.swap(false, Ordering::Relaxed) {
            return Err(error(
                ErrorKind::WriteUncertain,
                "test append outcome unknown",
            ));
        }
        let kind = records.last().and_then(|record| {
            str_field(record, "type").or_else(|| {
                record
                    .contains_key("usage_boundary_uuid")
                    .then_some("rewind")
                    .or_else(|| str_field(record, "role"))
            })
        });
        let slow = self
            .faults
            .slow_append
            .lock()
            .unwrap()
            .take_if(|value| Some(value.as_str()) == kind)
            .is_some();
        if slow {
            self.faults.entered.notify_one();
            self.faults.release.notified().await;
        }
        if kind == Some("interrupted")
            && self.faults.fail_interrupted.swap(false, Ordering::Relaxed)
        {
            return Err(error(
                ErrorKind::Unavailable,
                "injected interruption report failure",
            ));
        }
        if kind == Some("done") && self.faults.fail_done.swap(false, Ordering::Relaxed) {
            return Err(error(
                ErrorKind::Unavailable,
                "injected done append failure",
            ));
        }
        if kind == Some("done") && self.faults.unknown_done.swap(false, Ordering::Relaxed) {
            return Err(error(
                ErrorKind::WriteUncertain,
                "injected unknown done append",
            ));
        }
        let committed_uncertain = self
            .faults
            .commit_then_uncertain
            .swap(false, Ordering::Relaxed);
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("history.jsonl"))
            .await
            .map_err(io)?;
        for record in records {
            let text = serde_json::to_string(&record).unwrap();
            file.write_all(text.as_bytes()).await.map_err(io)?;
            file.write_all(b"\n").await.map_err(io)?;
        }
        file.sync_all().await.map_err(io)?;
        if committed_uncertain {
            return Err(error(
                ErrorKind::WriteUncertain,
                "test append committed before acknowledgement failed",
            ));
        }
        Ok(())
    }
    async fn read_aux(
        &self,
        key: &str,
        _: &CancellationToken,
    ) -> Result<Option<crate::boundary::json::OwnedDocument>> {
        read_json(&self.dir.join(key))
            .await
            .map(|value| value.map(Into::into))
    }
    async fn write_aux_owned(
        &self,
        key: &str,
        data: crate::boundary::json::OwnedDocument,
        _: &CancellationToken,
    ) -> Result<()> {
        if self.faults.fail_aux.swap(false, Ordering::Relaxed) {
            return Err(error(ErrorKind::Unavailable, "test aux write failed"));
        }
        save_json(&self.dir.join(key), data.into_document()).await
    }
    async fn delete_aux(&self, key: &str, _: &CancellationToken) -> Result<()> {
        tokio::fs::remove_file(self.dir.join(key)).await.map_err(io)
    }
    async fn seal(&self) -> Result<()> {
        self.sealed.store(true, Ordering::Relaxed);
        Ok(())
    }
}

async fn read_json(path: &Path) -> Result<Option<Document>> {
    match tokio::fs::read(path).await {
        Ok(data) => serde_json::from_slice(&data)
            .map(Some)
            .map_err(|err| error(ErrorKind::Internal, err.to_string())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io(err)),
    }
}

async fn save_json(path: &Path, document: Document) -> Result<()> {
    let temp = path.with_extension("tmp");
    let mut file = tokio::fs::File::create(&temp).await.map_err(io)?;
    file.write_all(&serde_json::to_vec(&document).unwrap())
        .await
        .map_err(io)?;
    file.sync_all().await.map_err(io)?;
    drop(file);
    tokio::fs::rename(temp, path).await.map_err(io)
}

struct Store {
    root: PathBuf,
    faults: Arc<Faults>,
}

impl Store {
    fn path(&self, id: &str, area: StorageArea) -> PathBuf {
        if area == StorageArea::Archived {
            self.root.join(".archive").join(id)
        } else {
            self.root.join(id)
        }
    }
}

#[async_trait]
impl SessionStore for Store {
    async fn resolve(&self, id: &str, _: &CancellationToken) -> Result<Option<StoredSession>> {
        for area in [StorageArea::Live, StorageArea::Archived] {
            let dir = self.path(id, area);
            if tokio::fs::try_exists(dir.join("metadata.json"))
                .await
                .map_err(io)?
                || tokio::fs::try_exists(dir.join("history.jsonl"))
                    .await
                    .map_err(io)?
            {
                return Ok(Some(StoredSession {
                    id: id.into(),
                    area,
                    generation: 1,
                }));
            }
        }
        Ok(None)
    }
    async fn claim(&self, id: &str, _: &CancellationToken) -> Result<StoredSession> {
        tokio::fs::create_dir_all(self.root.join(id))
            .await
            .map_err(io)?;
        Ok(StoredSession {
            id: id.into(),
            area: StorageArea::Live,
            generation: 1,
        })
    }
    async fn metadata(
        &self,
        session: &StoredSession,
        _: &CancellationToken,
    ) -> Result<Option<Document>> {
        read_json(&self.path(&session.id, session.area).join("metadata.json")).await
    }
    async fn save_metadata(
        &self,
        session: &StoredSession,
        data: Document,
        _: &CancellationToken,
    ) -> Result<()> {
        let slow = self
            .faults
            .slow_save
            .lock()
            .unwrap()
            .take_if(|id| id == &session.id)
            .is_some();
        if slow {
            self.faults.entered.notify_one();
            self.faults.release.notified().await;
        }
        if self
            .faults
            .fail_save
            .lock()
            .unwrap()
            .take_if(|id| id == &session.id)
            .is_some()
        {
            return Err(error(ErrorKind::Unavailable, "injected metadata failure"));
        }
        save_json(
            &self.path(&session.id, session.area).join("metadata.json"),
            data,
        )
        .await?;
        if self.faults.uncertain_save.swap(false, Ordering::Relaxed) {
            return Err(error(
                ErrorKind::WriteUncertain,
                "test metadata acknowledgement lost",
            ));
        }
        Ok(())
    }
    async fn summaries(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<StoredSummary>> {
        let directory = if area == StorageArea::Live {
            self.root.clone()
        } else {
            self.root.join(".archive")
        };
        let mut iter = tokio::fs::read_dir(directory).await.map_err(io)?;
        let mut rows = Vec::new();
        while let Some(item) = iter.next_entry().await.map_err(io)? {
            let id = item.file_name().into_string().unwrap();
            if id.starts_with('.') {
                continue;
            }
            let dir = self.path(&id, area);
            if tokio::fs::try_exists(dir.join("metadata.json"))
                .await
                .map_err(io)?
                || tokio::fs::try_exists(dir.join("history.jsonl"))
                    .await
                    .map_err(io)?
            {
                let session = StoredSession {
                    id,
                    area,
                    generation: 1,
                };
                let metadata = self.metadata(&session, &cancel).await?.unwrap_or_default();
                rows.push(Ok(StoredSummary {
                    session,
                    metadata,
                    first_user_message: None,
                }));
            }
        }
        Ok(Box::pin(futures_util::stream::iter(rows)))
    }
    async fn open_log(
        &self,
        session: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<Arc<dyn HistoryLog>> {
        TestGate::hold(&self.faults.open_gates, &session.id, cancel).await?;
        Ok(Arc::new(DiskLog {
            dir: self.path(&session.id, session.area),
            faults: self.faults.clone(),
            sealed: false.into(),
        }))
    }
    async fn files(
        &self,
        session: &StoredSession,
        _: &CancellationToken,
    ) -> Result<Arc<dyn SessionFiles>> {
        Ok(Arc::new(Files(self.path(&session.id, session.area))))
    }
    async fn archive(&self, id: &str, _: &CancellationToken) -> Result<()> {
        if self.faults.slow_archive.swap(false, Ordering::Relaxed) {
            self.faults.entered.notify_one();
            self.faults.release.notified().await;
        }
        tokio::fs::rename(
            self.path(id, StorageArea::Live),
            self.path(id, StorageArea::Archived),
        )
        .await
        .map_err(io)
    }
    async fn restore(&self, id: &str, _: &CancellationToken) -> Result<()> {
        tokio::fs::rename(
            self.path(id, StorageArea::Archived),
            self.path(id, StorageArea::Live),
        )
        .await
        .map_err(io)
    }
    async fn compress_archived(&self, _: ArchiveBudget, _: &CancellationToken) -> Result<usize> {
        Ok(0)
    }
}

pub(super) struct Config(pub(super) Document);
impl ConfigSource for Config {
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        Ok(Arc::new(Self(self.0.clone())))
    }
}
impl ConfigSnapshot for Config {
    fn model(&self, id: &str) -> Result<ModelBinding> {
        if !matches!(id, "probe/s2-storage" | "probe/alternative") {
            return Err(error(ErrorKind::InvalidInput, "unknown test model"));
        }
        Ok(ModelBinding {
            model_id: Some(id.into()),
            model_name: id.into(),
            provider_name: "probe".into(),
            display_name: None,
            vision: true,
            context_window_tokens: 128_000,
            keep_recent_tokens: 16_000,
        })
    }
    fn provider(&self, name: &str) -> Result<Arc<ProviderConfig>> {
        Ok(Arc::new(ProviderConfig {
            extensions_from_catalog: false,
            name: name.into(),
            protocol: ProviderProtocol::OpenAi,
            base_url: "http://127.0.0.1".into(),
            api_key: String::new(),
            options: Document::new(),
        }))
    }
    fn template(&self, name: Option<&str>) -> Result<AgentTemplate> {
        let name = name.unwrap_or("default");
        if name != "default" {
            return Err(error(ErrorKind::NotFound, "unknown test template"));
        }
        Ok(AgentTemplate {
            name: name.into(),
            model: self.model("probe/s2-storage")?,
            system_prompt: "test system".into(),
            tool_refs: Vec::new(),
            skill_patterns: Vec::new(),
            rule_patterns: Vec::new(),
            max_turns: None,
            yolo: None,
        })
    }
    fn expand_prompt(&self, name: &str, args: &str) -> Option<String> {
        (name == "test").then(|| format!("test {args}"))
    }
    fn effective(&self) -> &Document {
        &self.0
    }
}

#[derive(Default)]
struct Wake(Mutex<Vec<(String, Value)>>);
#[async_trait]
impl WakeEvents for Wake {
    async fn accept(&self, signal: WakeSignal, _: &CancellationToken) -> Result<()> {
        let event = match signal {
            WakeSignal::Ask(e) | WakeSignal::TurnResult(e) => e,
        };
        self.0.lock().unwrap().push((
            event.kind.clone(),
            Value::Object(crate::boundary::json::copy_document(&event.fields)),
        ));
        Ok(())
    }
    async fn cancel_for_session(&self, id: &str, _: &CancellationToken) -> Result<usize> {
        self.0.lock().unwrap().push(("archive".into(), json!(id)));
        Ok(1)
    }
}

struct Cache;
#[async_trait]
impl CacheLedger for Cache {
    async fn record(&self, _: CacheObservation, _: &CancellationToken) -> Result<Option<Document>> {
        Ok(None)
    }
    async fn report(&self, _: &str, _: usize, _: &CancellationToken) -> Result<Document> {
        Ok(object(json!({"calls":[],"forks":[],"summary":{}})))
    }
    async fn clear(&self, _: &str, _: &CancellationToken) -> Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Factory {
    opens: AtomicUsize,
    closes: Arc<AtomicUsize>,
    panic_at_close: Mutex<Option<String>>,
    aside_gates: GateMap,
    close_barrier: Mutex<Option<Arc<tokio::sync::Barrier>>>,
    emit_aside_done: AtomicBool,
}
struct TestAgent {
    owned: AgentSession,
    control: Arc<Control>,
    closes: Arc<AtomicUsize>,
    panic_at_close: bool,
    close_barrier: Option<Arc<tokio::sync::Barrier>>,
}
struct Control {
    settings: Mutex<AgentSettings>,
    answer: Mutex<Option<oneshot::Sender<String>>>,
}

#[async_trait]
impl AgentFactory for Factory {
    async fn open(&self, owned: AgentSession, _: &CancellationToken) -> Result<Box<dyn Agent>> {
        self.opens.fetch_add(1, Ordering::Relaxed);
        let control = Arc::new(Control {
            settings: Mutex::new(owned.settings.clone()),
            answer: Mutex::default(),
        });
        let panic_at_close =
            self.panic_at_close.lock().unwrap().as_deref() == Some(&owned.session_id);
        Ok(Box::new(TestAgent {
            owned,
            control,
            closes: self.closes.clone(),
            panic_at_close,
            close_barrier: self.close_barrier.lock().unwrap().clone(),
        }))
    }
    async fn aside(&self, request: AsideRequest, cancel: CancellationToken) -> Result<Document> {
        TestGate::hold(&self.aside_gates, &request.context.request_id, &cancel).await?;
        if cancel.is_cancelled() {
            return Err(error(ErrorKind::Cancelled, "cancelled"));
        }
        let result = object(json!({"content":request.question}));
        if self.emit_aside_done.load(Ordering::Relaxed) {
            request.events.publish(
                Audience::Session,
                event(
                    &request.context.session_id,
                    &request.context.request_id,
                    "aside_done",
                    result.clone(),
                    false,
                ),
            )?;
        }
        Ok(result)
    }
}
#[async_trait]
impl AgentControl for Control {
    async fn answer(&self, answer: FeedbackAnswer, _: &CancellationToken) -> Result<()> {
        self.answer
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| error(ErrorKind::InvalidInput, "stale answer"))?
            .send(answer.content)
            .map_err(|_| error(ErrorKind::InvalidInput, "stale answer"))
    }
    fn live_snapshot(&self) -> StreamSnapshot {
        StreamSnapshot {
            attempt: None,
            blocks: Vec::new(),
            pending_tools: Vec::new(),
            unfinished_tool_calls: 0,
        }
    }
    fn request_snapshot(&self) -> Result<AgentRequestSnapshot> {
        let settings = self.settings.lock().unwrap();
        Ok(AgentRequestSnapshot {
            prefix: RequestSnapshot {
                messages: Arc::default(),
                tools: Arc::default(),
                cache_parts: Arc::default(),
            },
            model: settings.model.clone(),
            thinking: settings.thinking,
            reasoning_effort: settings.reasoning_effort.clone(),
        })
    }
}

impl TestAgent {
    async fn append(&self, records: Vec<Document>, cancel: &CancellationToken) -> Result<()> {
        let mut source = self.owned.history.records(cancel.child_token()).await?;
        let mut last = None;
        while let Some(row) = source.next().await {
            last = str_field(&*row?, "uuid").map(str::to_owned);
        }
        let mut batch = Vec::new();
        for mut record in records {
            let id = str_field(&record, "uuid")
                .map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            record.insert("uuid".into(), id.clone().into());
            if let Some(parent) = last {
                record.insert("parent_uuid".into(), parent.into());
            }
            last = Some(id);
            batch.push(record);
        }
        self.owned.history.append(batch, cancel).await
    }
}

#[async_trait]
impl Agent for TestAgent {
    fn control(&self) -> Arc<dyn AgentControl> {
        self.control.clone()
    }
    async fn configure(&mut self, settings: AgentSettings, _: &CancellationToken) -> Result<()> {
        *self.control.settings.lock().unwrap() = settings;
        Ok(())
    }
    async fn run_turn(
        &mut self,
        mut input: TurnInput,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome> {
        let id = &self.owned.session_id;
        let request = input.context.request_id.clone();
        let text = input
            .messages
            .iter()
            .map(|input| input.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        self.append(
            vec![object(
                json!({"role":"user","content":text,"sender":"user"}),
            )],
            &cancel,
        )
        .await?;
        let emit = |kind, fields| {
            self.owned
                .events
                .publish(Audience::Session, event(id, &request, kind, fields, false))
        };
        emit("user_message_committed", Document::new())?;
        emit("user_message_accepted", object(json!({"sender":"user"})))?;
        emit("turn_started", Document::new())?;
        if matches!(text.as_str(), "ask" | "steer") {
            let (sender, receiver) = oneshot::channel();
            *self.control.answer.lock().unwrap() = Some(sender);
            let ask = event(
                id,
                &request,
                "ask",
                object(json!({"tool_call_id":"ask-1","questions":[]})),
                true,
            );
            self.append(vec![event_record(&ask, None)], &cancel).await?;
            self.owned.events.publish(Audience::Session, ask)?;
            let answered =
                tokio::select! {outcome=receiver=>outcome.ok(),()=cancel.cancelled()=>None};
            self.control.answer.lock().unwrap().take();
            let settled = event(
                id,
                &request,
                "ask_settled",
                object(
                    json!({"tool_call_id":"ask-1","questions":[],"state":if answered.is_some(){"answered"}else{"interrupted"},"answer":answered}),
                ),
                true,
            );
            self.append(
                vec![event_record(&settled, None)],
                &CancellationToken::new(),
            )
            .await?;
            self.owned.events.publish(Audience::Session, settled)?;
            if answered.is_none() {
                return Ok(TurnOutcome::Interrupted);
            }
            if text == "steer" {
                let Some(batch) = input.reserve_steer(true, true, &cancel).await? else {
                    return Err(error(ErrorKind::Internal, "missing test steer batch"));
                };
                let content = batch
                    .messages()
                    .iter()
                    .map(|message| message.content.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                self.append(
                    vec![object(
                        json!({"role":"user","content":content,"sender":"user"}),
                    )],
                    &cancel,
                )
                .await?;
                batch.settle(SteerDisposition::Committed).await?;
            }
        }
        emit("text", object(json!({"content":"reply ✓"})))?;
        let output =
            object(json!({"role":"assistant","content_blocks":[{"type":"text","text":"reply ✓"}]}));
        self.append(vec![output], &cancel).await?;
        let fields = object(
            json!({"subtype":"success","result":"reply ✓","is_error":false,"num_turns":1,"duration_ms":1,"errors":[]}),
        );
        let terminal = event(id, &request, "turn_result", fields.clone(), true);
        self.append(vec![event_record(&terminal, None)], &cancel)
            .await?;
        Ok(TurnOutcome::Settled(fields))
    }
    async fn compact(
        &mut self,
        _: RequestContext,
        _: Option<String>,
        _: CancellationToken,
    ) -> Result<Document> {
        Ok(object(json!({"original_tokens":7,"compressed_tokens":3})))
    }
    async fn close(self: Box<Self>) -> Result<()> {
        if let Some(barrier) = &self.close_barrier {
            barrier.wait().await;
        }
        self.closes.fetch_add(1, Ordering::Relaxed);
        assert!(!self.panic_at_close, "injected close panic");
        Ok(())
    }
}

pub(super) async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(8), future)
        .await
        .unwrap()
}

pub(super) struct BlockingGate {
    entered: oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

impl BlockingGate {
    pub(super) fn new() -> (Self, oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered, observed) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        (
            Self {
                entered,
                release: held,
            },
            observed,
            release,
        )
    }

    pub(super) fn wait(self) {
        self.entered.send(()).unwrap();
        self.release.recv_timeout(Duration::from_secs(8)).unwrap();
    }
}

pub(super) struct Fixture {
    root: tempfile::TempDir,
    store: Arc<Store>,
    factory: Arc<Factory>,
    wake: Arc<Wake>,
    cancel: CancellationToken,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".archive")).unwrap();
        std::fs::create_dir(root.path().join("memory")).unwrap();
        let store = Arc::new(Store {
            root: root.path().into(),
            faults: Arc::default(),
        });
        Self {
            root,
            store,
            factory: Arc::default(),
            wake: Arc::default(),
            cancel: CancellationToken::new(),
        }
    }
    pub(super) fn emit_aside_done(&self) {
        self.factory.emit_aside_done.store(true, Ordering::Relaxed);
    }

    pub(super) fn sessions(&self) -> Arc<Sessions> {
        self.sessions_with_wake(self.wake.clone())
    }

    fn sessions_with_wake(&self, wake: Arc<dyn WakeEvents>) -> Arc<Sessions> {
        self.sessions_with_config(wake, Document::new())
    }

    fn sessions_with_config(
        &self,
        wake: Arc<dyn WakeEvents>,
        effective: Document,
    ) -> Arc<Sessions> {
        new(SessionDependencies {
            file_store: self.store.clone(),
            memory_store: Arc::new(Store {
                root: self.root.path().join("memory"),
                faults: Arc::default(),
            }),
            config: Arc::new(Config(effective)),
            agents: self.factory.clone(),
            memory: None,
            cache: Arc::new(Cache),
            wake,
        })
        .unwrap()
    }
    pub(super) async fn create(&self, sessions: &Sessions, id: &str) {
        assert_eq!(
            sessions
                .create(
                    CreateSession {
                        session_id: Some(id.into()),
                        ..Default::default()
                    },
                    &self.cancel
                )
                .await
                .unwrap()
                .session_id,
            id
        );
    }
    pub(super) async fn sub(
        &self,
        sessions: &Sessions,
        id: &str,
        replay: bool,
    ) -> EventSubscription {
        sessions
            .subscribe(
                SessionSubscription {
                    session_id: id.into(),
                    client_id: "test".into(),
                    replay,
                    kinds: None,
                },
                self.cancel.child_token(),
            )
            .await
            .unwrap()
    }
    pub(super) async fn send(
        &self,
        sessions: &Sessions,
        id: &str,
        request: &str,
        text: &str,
    ) -> Result<()> {
        sessions.post(input(id, request, text), &self.cancel).await
    }
}

fn input(id: &str, request: &str, text: &str) -> InboundMessage {
    InboundMessage {
        context: context(id, request),
        content: text.into(),
        media: Vec::new(),
        tool_call_id: None,
        origin_session_id: None,
        sender: None,
    }
}
pub(super) fn context(id: &str, request: &str) -> RequestContext {
    RequestContext {
        session_id: id.into(),
        request_id: request.into(),
        client_id: None,
    }
}

pub(super) async fn take(sub: &mut EventSubscription, kind: &str) -> crate::boundary::event::Event {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = sub.events.next().await.unwrap().unwrap();
            if event.kind == kind {
                return event;
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn create_send_and_restart_preserves_causal_history() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "session-one").await;
    assert!(f.root.path().join("session-one/metadata.json").is_file());
    assert!(!f.root.path().join("session-one/history.jsonl").exists());
    assert!(
        sessions
            .list(SessionListFilter::default(), &f.cancel)
            .await
            .unwrap()
            .is_empty()
    );
    let mut sub = f.sub(&sessions, "session-one", true).await;
    assert_eq!(
        sub.events.next().await.unwrap().unwrap().kind,
        "sync_session"
    );
    assert_eq!(
        sub.events.next().await.unwrap().unwrap().kind,
        "session_init"
    );
    assert_eq!(
        sub.events.next().await.unwrap().unwrap().kind,
        "context_stats"
    );
    f.send(&sessions, "session-one", "first", "hello")
        .await
        .unwrap();
    let mut kinds = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), sub.events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(event.request_id, "first");
        kinds.push(event.kind.clone());
        if event.kind == "done" {
            break;
        }
    }
    assert_eq!(
        kinds,
        [
            "delivered",
            "user_message_queued",
            "user_message_committed",
            "user_message_accepted",
            "turn_started",
            "text",
            "turn_result",
            "done"
        ]
    );
    assert_eq!(
        f.send(&sessions, "session-one", "first", "retry")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    let status = sessions.status("session-one", &f.cancel).await.unwrap();
    assert_eq!(status.status, SessionStatus::Idle);
    assert_eq!(status.last_turn_subtype.as_deref(), Some("success"));
    sessions.shutdown().await.unwrap();
    assert_eq!(f.factory.closes.load(Ordering::Relaxed), 1);
    assert!(
        f.wake
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|(key, v)| key == "turn_result" && v["result"] == "reply ✓")
    );
    let restarted = f.sessions();
    assert_eq!(
        restarted
            .status("session-one", &f.cancel)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        restarted
            .list(SessionListFilter::default(), &f.cancel)
            .await
            .unwrap()[0]
            .fields["status"],
        "inactive"
    );
    let mut replay = f.sub(&restarted, "session-one", true).await;
    let sync = take(&mut replay, "sync_session").await;
    assert_eq!(sync.fields["messages"][0]["content"], "hello");
    assert_eq!(sync.fields["messages"][1]["content"], "reply ✓");
    assert_eq!(sync.fields["messages"][1]["turn_result"]["is_error"], false);
    assert_eq!(
        restarted
            .status("session-one", &f.cancel)
            .await
            .unwrap()
            .last_turn_end,
        status.last_turn_end
    );
    let text = tokio::fs::read_to_string(f.root.path().join("session-one/history.jsonl"))
        .await
        .unwrap();
    assert!(!text.contains("\"result\":"));
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_claim_and_slow_metadata_isolate_sessions_and_settle_after_caller_drop() {
    let f = Fixture::new();
    let sessions = f.sessions();
    let (a, b) = tokio::join!(f.create(&sessions, "slow"), f.create(&sessions, "slow"));
    let ((), ()) = (a, b);
    assert_eq!(f.factory.opens.load(Ordering::Relaxed), 1);
    f.create(&sessions, "fast").await;
    let mut fast = f.sub(&sessions, "fast", false).await;
    let mut slow = f.sub(&sessions, "slow", false).await;
    *f.store.faults.slow_save.lock().unwrap() = Some("slow".into());
    let task = tokio::spawn({
        let sessions = sessions.clone();
        let cancel = f.cancel.clone();
        async move {
            sessions
                .post(
                    input("slow", "slow-1", "accepted after caller drop"),
                    &cancel,
                )
                .await
        }
    });
    f.store.faults.entered.notified().await;
    task.abort();
    let _ = task.await;
    tokio::time::timeout(
        Duration::from_secs(2),
        f.send(&sessions, "fast", "fast-1", "fast text"),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(take(&mut fast, "done").await.request_id, "fast-1");
    f.store.faults.release.notify_one();
    assert_eq!(take(&mut slow, "done").await.request_id, "slow-1");
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn ask_steer_backlog_interrupt_and_dropped_ids() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "ask-session").await;
    let mut watch = f.sub(&sessions, "ask-session", false).await;
    f.send(&sessions, "ask-session", "steer-1", "steer")
        .await
        .unwrap();
    take(&mut watch, "ask").await;
    assert_eq!(
        sessions
            .status("ask-session", &f.cancel)
            .await
            .unwrap()
            .status,
        SessionStatus::Waiting
    );
    f.send(&sessions, "ask-session", "late", "steered content")
        .await
        .unwrap();
    let mut answer = input("ask-session", "reply-1", "/test yes");
    answer.tool_call_id = Some("ask-1".into());
    sessions.post(answer, &f.cancel).await.unwrap();
    assert_eq!(
        take(&mut watch, "ask_settled").await.fields["answer"],
        "test yes"
    );
    take(&mut watch, "done").await;
    assert_eq!(
        sessions.get("ask-session", &f.cancel).await.unwrap()["messages"][1]["content"],
        "steered content"
    );
    f.send(&sessions, "ask-session", "ask-2", "ask")
        .await
        .unwrap();
    take(&mut watch, "ask").await;
    let queued: Vec<_> = (0..66).map(|index| format!("queued-{index}")).collect();
    for id in &queued {
        f.send(&sessions, "ask-session", id, "queued")
            .await
            .unwrap();
        assert_eq!(take(&mut watch, "delivered").await.request_id, *id);
        assert_eq!(
            take(&mut watch, "user_message_queued").await.request_id,
            *id
        );
    }
    sessions.interrupt("ask-session", &f.cancel).await.unwrap();
    let interrupted = take(&mut watch, "interrupted").await;
    assert_eq!(interrupted.fields["dropped_request_ids"], json!(queued));
    assert_eq!(
        sessions
            .status("ask-session", &f.cancel)
            .await
            .unwrap()
            .last_turn_subtype
            .as_deref(),
        Some("success")
    );
    assert_eq!(
        WakeSessions::state(sessions.as_ref(), "ask-session", &f.cancel)
            .await
            .unwrap(),
        WakeSessionState::Live {
            will_run_again: false
        }
    );
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn ordinary_delivery_precedes_failed_metadata_without_admitting_input() {
    let f = Fixture::new();
    let sessions = f.sessions();
    let sid = "metadata-ack";
    let rid = "same-id";
    f.create(&sessions, sid).await;
    let live = sessions.core.live(sid).unwrap();
    let original = live.state.lock().unwrap().meta.clone();
    let mut watch = f.sub(&sessions, sid, false).await;
    take(&mut watch, "context_stats").await;

    assert_eq!(
        f.send(&sessions, sid, "invalid", " ")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    *live.gate.volatile_fence.lock().unwrap() = Some(live.stored.generation());
    assert_eq!(
        f.send(&sessions, sid, "fenced", "unavailable")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    *live.gate.volatile_fence.lock().unwrap() = None;
    assert!(futures_util::poll!(watch.events.next()).is_pending());

    *f.store.faults.slow_save.lock().unwrap() = Some(sid.into());
    *f.store.faults.fail_save.lock().unwrap() = Some(sid.into());
    let caller = f.cancel.child_token();
    let request = tokio::spawn({
        let sessions = sessions.clone();
        let caller = caller.clone();
        async move {
            sessions
                .post(input(sid, rid, "failed title"), &caller)
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), f.store.faults.entered.notified())
        .await
        .unwrap();
    assert_eq!(take(&mut watch, "delivered").await.request_id, rid);
    assert!(futures_util::poll!(watch.events.next()).is_pending());
    {
        let state = live.state.lock().unwrap();
        assert!(state.queue.is_empty() && state.pending.is_empty());
        assert_eq!(*state.meta, *original);
        assert_eq!(
            state.check_request_id(rid).unwrap_err().kind,
            ErrorKind::InvalidInput
        );
    }
    assert!(live.gate.serial.try_lock().is_err());
    assert!(!f.root.path().join(sid).join("history.jsonl").exists());

    let waiting = f.cancel.child_token();
    let duplicate = sessions.post(input(sid, rid, "cancelled duplicate"), &waiting);
    tokio::pin!(duplicate);
    assert!(futures_util::poll!(&mut duplicate).is_pending());
    waiting.cancel();
    assert_eq!(duplicate.await.unwrap_err().kind, ErrorKind::Cancelled);
    caller.cancel();
    assert!(!request.is_finished());
    f.store.faults.release.notify_one();
    let err = request.await.unwrap().unwrap_err();
    assert_eq!(err.kind, ErrorKind::Unavailable);
    assert_eq!(err.detail, "injected metadata failure");
    {
        let state = live.state.lock().unwrap();
        state.check_request_id(rid).unwrap();
        assert_eq!(*state.meta, *original);
        assert!(state.queue.is_empty() && state.pending.is_empty());
    }
    assert!(futures_util::poll!(watch.events.next()).is_pending());
    assert!(!f.root.path().join(sid).join("history.jsonl").exists());

    f.send(&sessions, sid, rid, "accepted title").await.unwrap();
    assert_eq!(take(&mut watch, "delivered").await.request_id, rid);
    assert_eq!(
        take(&mut watch, "user_message_queued").await.request_id,
        rid
    );
    assert_eq!(take(&mut watch, "done").await.request_id, rid);
    assert_eq!(
        f.send(&sessions, sid, rid, "duplicate after admission")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    assert!(futures_util::poll!(watch.events.next()).is_pending());
    let view = sessions.get(sid, &f.cancel).await.unwrap();
    assert_eq!(view["name"], "accepted title");
    assert_eq!(view["messages"][0]["content"], "accepted title");
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn write_failure_retries_and_unknown_append_is_fenced() {
    let f = Fixture::new();
    let sessions = f.sessions();
    *f.store.faults.fail_save.lock().unwrap() = Some("rollback".into());
    assert!(
        sessions
            .create(
                CreateSession {
                    session_id: Some("rollback".into()),
                    ..Default::default()
                },
                &f.cancel
            )
            .await
            .is_err()
    );
    assert!(!f.root.path().join("rollback/metadata.json").exists());
    f.create(&sessions, "rollback").await;
    *f.store.faults.fail_save.lock().unwrap() = Some("rollback".into());
    assert!(
        f.send(&sessions, "rollback", "fail", "bad title")
            .await
            .is_err()
    );
    assert!(sessions.get("rollback", &f.cancel).await.unwrap()["name"].is_null());
    assert!(!f.root.path().join("rollback/history.jsonl").exists());
    let mut watch = f.sub(&sessions, "rollback", false).await;
    f.store.faults.fail_append.store(true, Ordering::Relaxed);
    f.send(&sessions, "rollback", "fail", "second title")
        .await
        .unwrap();
    let verdict = take(&mut watch, "turn_result").await;
    assert_eq!(verdict.fields["subtype"], "error_during_execution");
    assert_eq!(
        f.send(&sessions, "rollback", "third", "forbidden without recovery")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    drop(watch);
    assert!(sessions.release("rollback", &f.cancel).await.unwrap().0);
    let mut watch = f.sub(&sessions, "rollback", true).await;
    assert_eq!(
        f.send(&sessions, "rollback", "fail", "ambiguous retry")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    let sync = take(&mut watch, "sync_session").await;
    assert_eq!(sync.fields["messages"], json!([]));
    assert_eq!(
        f.send(&sessions, "rollback", "different-id", "still fenced")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    sessions.shutdown().await.unwrap();
    let restarted = f.sessions();
    let _watch = f.sub(&restarted, "rollback", true).await;
    assert_eq!(
        f.send(&restarted, "rollback", "fail", "ambiguous after restart")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn slow_subscription_retains_order_and_drop_detaches_only_that_subscription() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "stream").await;
    let mut slow = f.sub(&sessions, "stream", false).await;
    let mut healthy = f.sub(&sessions, "stream", false).await;
    take(&mut slow, "context_stats").await;
    take(&mut healthy, "context_stats").await;
    let live = sessions.core.live("stream").unwrap();
    for index in 0..160 {
        live.bus.send(
            &Audience::Session,
            event(
                "stream",
                "test",
                "text",
                object(json!({"index":index})),
                false,
            ),
        );
        assert_eq!(take(&mut healthy, "text").await.fields["index"], index);
    }
    for index in 0..160 {
        assert_eq!(take(&mut slow, "text").await.fields["index"], index);
    }
    assert!(futures_util::poll!(slow.events.next()).is_pending());
    drop(slow);
    assert_eq!(
        sessions
            .release("stream", &f.cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    drop(healthy);
    assert!(sessions.release("stream", &f.cancel).await.unwrap().0);
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn list_tag_fork_rewind_archive_and_cold_restore() {
    let f = Fixture::new();
    let sessions = f.sessions();
    let mut list = sessions.watch_list(f.cancel.child_token()).await.unwrap();
    f.create(&sessions, "tree").await;
    sessions
        .tag("tree", vec!["marked".into()], vec![], &f.cancel)
        .await
        .unwrap();
    assert!(
        matches!(list.changes.next().await.unwrap().unwrap(),crate::session::api::SessionListChange::Changed(id) if id=="tree")
    );
    assert_eq!(
        sessions
            .list_row("tree", &f.cancel)
            .await
            .unwrap()
            .unwrap()
            .fields["tags"][0],
        "marked"
    );
    let mut obs = f.sub(&sessions, "tree", false).await;
    f.send(&sessions, "tree", "seed", "seed").await.unwrap();
    take(&mut obs, "done").await;
    let targets = sessions.branches("tree", &f.cancel).await.unwrap();
    let uuid = targets["targets"][0]["uuid"].as_str().unwrap();
    let (child, draft) = sessions.fork("tree", uuid, &f.cancel).await.unwrap();
    assert_eq!(draft.as_deref(), Some("seed"));
    assert!(
        sessions.get(&child, &f.cancel).await.unwrap()["messages"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        sessions
            .rewind(context("tree", "rewind"), uuid, &f.cancel)
            .await
            .unwrap()
            .as_deref(),
        Some("seed")
    );
    assert_eq!(
        sessions.get("tree", &f.cancel).await.unwrap()["messages"][0]["content"],
        "[rewind_to_root]"
    );
    drop(obs);
    assert_eq!(
        sessions
            .set_archived("tree", true, &f.cancel)
            .await
            .unwrap()["changed"],
        true
    );
    assert!(
        sessions
            .list_row("tree", &f.cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        sessions.list_archived(&f.cancel).await.unwrap()[0]["id"],
        "tree"
    );
    assert_eq!(
        sessions
            .set_archived("tree", false, &f.cancel)
            .await
            .unwrap()["changed"],
        true
    );
    sessions.resume("tree", None, &f.cancel).await.unwrap();
    assert_eq!(
        sessions
            .list_row("tree", &f.cancel)
            .await
            .unwrap()
            .unwrap()
            .fields["name"],
        title_line("seed").unwrap()
    );
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn history_projection_retains_records_from_python_base() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "projection").await;
    let live = sessions.core.live("projection").unwrap();
    live.log.append(vec![object(json!({"role":"tool","uuid":"known-id","tool_call_id":"call","tool_success":false,"content":"observed failure"}))],&f.cancel).await.unwrap();
    let result = sessions.get("projection", &f.cancel).await.unwrap();
    assert_eq!(result["messages"][0]["tool_success"], false);
    {
        let source = std::env::var_os("WING_S3_TEST_BASE_SAMPLE").map(PathBuf::from);
        let id = "s2-store-roundtrip";
        let dir = f.root.path().join(id);
        tokio::fs::create_dir(&dir).await.unwrap();
        for (name, fixture) in [
            (
                "metadata.json",
                include_str!("tests/real/base/metadata.json"),
            ),
            (
                "history.jsonl",
                include_str!("tests/real/base/history.jsonl"),
            ),
        ] {
            if let Some(source) = &source {
                tokio::fs::copy(source.join(name), dir.join(name))
                    .await
                    .unwrap();
            } else {
                tokio::fs::write(dir.join(name), fixture).await.unwrap();
            }
        }
        let identity = sessions.resume(id, None, &f.cancel).await.unwrap();
        assert_eq!(identity.title.as_deref(), Some("读取 synthetic fixture"));
        let mut sub = f.sub(&sessions, id, true).await;
        let sync = take(&mut sub, "sync_session").await;
        let baseline: Value = if let Some(tape) = std::env::var_os("WING_S3_TEST_BASE_SYNC") {
            let tape = tokio::fs::read_to_string(tape).await.unwrap();
            tape.lines()
                .find_map(|line| {
                    let entry: Value = serde_json::from_str(line).ok()?;
                    let frame: Value = serde_json::from_str(entry["text"].as_str()?).ok()?;
                    (frame["type"] == "sync_session" && frame["session_id"] == id).then_some(frame)
                })
                .expect("real Python sync_session frame")
        } else {
            serde_json::from_str(include_str!("tests/real/base/sync.json")).unwrap()
        };
        for key in [
            "messages",
            "status",
            "events",
            "usage",
            "uncommitted_tools",
            "pending_user_messages",
            "tool_execution_timings",
        ] {
            assert_eq!(
                sync.fields.get(key),
                baseline.get(key),
                "Python snapshot {key}"
            );
        }
        eprintln!("matched seven fields to the original Python WS snapshot");
        let messages = sync.fields["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1]["tool_calls"][0]["id"], "call_0_0");
        assert_eq!(messages[2]["tool_call_id"], "call_0_0");
        assert_eq!(messages[2]["tool_success"], true);
        assert!(
            messages[2]["content"]
                .as_str()
                .unwrap()
                .contains("synthetic payload λ")
        );
        assert_eq!(messages[3]["content"], "read complete ✓");
        assert_eq!(
            sessions
                .status(id, &f.cancel)
                .await
                .unwrap()
                .last_turn_subtype
                .as_deref(),
            Some("success")
        );
    }
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn feedback_bypasses_a_stalled_ordinary_admission() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "feedback").await;
    let mut events = f.sub(&sessions, "feedback", false).await;
    f.send(&sessions, "feedback", "question", "ask")
        .await
        .unwrap();
    take(&mut events, "ask").await;
    *f.store.faults.slow_save.lock().unwrap() = Some("feedback".into());
    let submit = tokio::spawn({
        let sessions = sessions.clone();
        let cancel = f.cancel.clone();
        async move {
            sessions
                .post(input("feedback", "ordinary", "pending"), &cancel)
                .await
        }
    });
    f.store.faults.entered.notified().await;
    let answer = tokio::spawn({
        let sessions = sessions.clone();
        let cancel = f.cancel.clone();
        async move {
            let mut input = input("feedback", "answer", "confirmed");
            input.tool_call_id = Some("ask-1".into());
            sessions.post(input, &cancel).await
        }
    });
    let settled = take(&mut events, "ask_settled").await;
    assert_eq!(settled.fields["answer"], "confirmed");
    f.store.faults.release.notify_one();
    submit.await.unwrap().unwrap();
    answer.await.unwrap().unwrap();
    take(&mut events, "done").await;
    take(&mut events, "done").await;
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn updates_validate_and_persist_effective_model_and_title() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "identity").await;
    let first = crate::session::api::SessionUpdate {
        title: Some("named".into()),
        model_id: Some("probe/alternative".into()),
        thinking: Some(false),
        ..Default::default()
    };
    sessions
        .update(context("identity", "update"), first, &f.cancel)
        .await
        .unwrap();
    assert_eq!(
        sessions.info("identity", &f.cancel).await.unwrap()["model_id"],
        "probe/alternative"
    );
    *f.store.faults.fail_save.lock().unwrap() = Some("identity".into());
    let failed = crate::session::api::SessionUpdate {
        title: Some("discard".into()),
        model_id: Some("probe/s2-storage".into()),
        ..Default::default()
    };
    assert!(
        sessions
            .update(context("identity", "rollback"), failed, &f.cancel)
            .await
            .is_err()
    );
    let identity = sessions.info("identity", &f.cancel).await.unwrap();
    assert_eq!(identity["model_id"], "probe/alternative");
    assert_eq!(identity["session_name"], "named");
    assert!(sessions.release("identity", &f.cancel).await.unwrap().0);
    let filtered = sessions
        .list(
            SessionListFilter {
                statuses: Some(vec![SessionStatus::Inactive]),
                ..Default::default()
            },
            &f.cancel,
        )
        .await
        .unwrap();
    assert_eq!(filtered[0].fields["model_id"], "probe/alternative");
    let resumed = sessions.resume("identity", None, &f.cancel).await.unwrap();
    assert_eq!(resumed.title.as_deref(), Some("named"));
    assert_eq!(
        sessions.info("identity", &f.cancel).await.unwrap()["model_id"],
        "probe/alternative"
    );
    let resources = crate::boundary::session::SessionAccess::resources(
        sessions.as_ref(),
        "identity",
        &f.cancel,
    )
    .await
    .unwrap();
    assert_eq!(resources.session_id, "identity");
    let aside = sessions
        .aside(
            context("identity", "aside-1"),
            "isolated question".into(),
            f.cancel.child_token(),
        )
        .await
        .unwrap();
    assert_eq!(aside["content"], "isolated question");
    assert_eq!(
        sessions
            .compact(context("identity", "compact-1"), None, &f.cancel)
            .await
            .unwrap(),
        object(json!({"original_tokens":7,"compressed_tokens":3}))
    );
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn stream_cut_keeps_pending_tool_arguments_and_filters_only_live_events() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "midturn").await;
    let live = sessions.core.live("midturn").unwrap();
    let publish = |kind, fields| {
        live.bus.publish(
            Audience::Session,
            event("midturn", "stream", kind, fields, false),
        )
    };
    publish("reasoning", object(json!({"content":"thinking"}))).unwrap();
    publish("text", object(json!({"content":"partial"}))).unwrap();
    publish(
        "tool_call_stream",
        object(json!({"tool_call_id":"tool-0","tool_name":"Read","args_fragment":"{\""})),
    )
    .unwrap();
    publish(
        "tool_execution_timing",
        object(json!({"tool_call_id":"tool-0","timing":{"running":true,"elapsed_ms":12}})),
    )
    .unwrap();
    let watch = |kinds| SessionSubscription {
        session_id: "midturn".into(),
        client_id: "narrow".into(),
        replay: true,
        kinds,
    };
    assert_eq!(
        sessions
            .subscribe(
                watch(Some([String::from("invented")].into())),
                f.cancel.child_token()
            )
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::InvalidInput
    );
    let mut sub = sessions
        .subscribe(
            watch(Some([String::from("text")].into())),
            f.cancel.child_token(),
        )
        .await
        .unwrap();
    let sync = take(&mut sub, "sync_session").await;
    assert_eq!(sync.fields["uncommitted"]["content"], "partial");
    assert_eq!(sync.fields["uncommitted"]["reasoning_content"], "thinking");
    assert_eq!(sync.fields["uncommitted_tools"][0]["args_fragment"], "{\"");
    assert_eq!(
        sync.fields["tool_execution_timings"]["tool-0"]["elapsed_ms"],
        12
    );
    publish("reasoning", object(json!({"content":"excluded"}))).unwrap();
    publish("text", object(json!({"content":" included"}))).unwrap();
    assert_eq!(
        sub.events.next().await.unwrap().unwrap().kind,
        "session_init"
    );
    assert_eq!(
        sub.events.next().await.unwrap().unwrap().kind,
        "context_stats"
    );
    assert_eq!(
        sub.events.next().await.unwrap().unwrap().fields["content"],
        " included"
    );
    drop(sub);
    let quiet = sessions
        .subscribe(watch(Some(Default::default())), f.cancel.child_token())
        .await
        .unwrap();
    assert_eq!(
        sessions
            .release("midturn", &f.cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    drop(quiet);
    let long = "x".repeat(4 * 1024 * 1024);
    publish("text", object(json!({"content":long}))).unwrap();
    publish("text", object(json!({"content":"tail"}))).unwrap();
    let mut replay = sessions
        .subscribe(watch(None), f.cancel.child_token())
        .await
        .unwrap();
    let full = take(&mut replay, "sync_session").await;
    assert!(
        full.fields["uncommitted"]["content"].as_str()
            == Some(&format!("partial included{long}tail"))
    );
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn maintenance_evicts_only_unpinned_sessions_and_archives_stale_file_sessions() {
    use crate::boundary::services::SessionMaintenance;
    let f = Fixture::new();
    let sessions = f.sessions();
    for id in ["old", "pinned"] {
        let request = CreateSession {
            session_id: Some(id.into()),
            title: Some(id.into()),
            ..Default::default()
        };
        sessions.create(request, &f.cancel).await.unwrap();
        let live = sessions.core.live(id).unwrap();
        let mut meta = (*live.state.lock().unwrap().meta).clone();
        meta.insert("last_interaction".into(), "2000-01-01T00:00:00".into());
        live.state.lock().unwrap().touched = std::time::Instant::now() - Duration::from_secs(1900);
        live.save(meta).await.unwrap();
    }
    let pinned = f.sub(&sessions, "pinned", false).await;
    assert_eq!(sessions.evict_idle(&f.cancel).await.unwrap(), ["old"]);
    assert_eq!(sessions.archive_stale(&f.cancel).await.unwrap(), ["old"]);
    assert_eq!(sessions.compress_archived(&f.cancel).await.unwrap(), 0);
    sessions.flush_usage(&f.cancel).await.unwrap();
    assert_eq!(
        sessions
            .canonical_session_id("old", &f.cancel)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        sessions.cache("old", 20, &f.cancel).await.unwrap()["summary"]["calls"],
        0
    );
    assert_eq!(
        WakeSessions::state(sessions.as_ref(), "old", &f.cancel)
            .await
            .unwrap(),
        WakeSessionState::Archived
    );
    let mut events = f.sub(&sessions, "pinned", false).await;
    let delivery = crate::boundary::services::WakeDelivery {
        session_id: "pinned".into(),
        content: "wake payload".into(),
        request_id: "wake-1".into(),
        origin_session_id: Some("old".into()),
    };
    sessions.deliver(delivery, &f.cancel).await.unwrap();
    assert_eq!(
        take(&mut events, "user_message_queued").await.fields["sender"],
        "wake"
    );
    take(&mut events, "done").await;
    drop(pinned);
    sessions.shutdown().await.unwrap();
}

#[test]
fn metadata_and_history_cover_legacy_projection_and_pending_values() {
    use super::metadata::{
        apply_tags, default_usage, sort_time, valid_id, validate_request_id, validate_title,
    };
    assert!(!valid_id("a/../b"));
    assert!(!valid_id("a\u{7f}"));
    assert!(valid_id("普通 session"));
    assert!(validate_title("x\ny").is_err());
    assert!(validate_request_id("invalid id").is_err());
    assert!(sort_time("20261223-230000-test", &Document::new()) > 0.0);
    assert_eq!(sort_time("opaque", &Document::new()), 0.0);
    let mut meta = object(
        json!({"tags":["repeat","repeat","bad value"],"tag_meta":{"repeat":{"added_at":"2026-01-01T00:00:00"}}}),
    );
    let (tags, changed) =
        apply_tags("x", &mut meta, vec!["keep".into()], vec!["repeat".into()]).unwrap();
    assert!(changed);
    assert_eq!(tags["removed"], json!(["repeat"]));
    assert_eq!(tags["tags"], json!(["keep"]));
    assert!(apply_tags("x", &mut meta, vec!["-bad".into()], vec![]).is_err());
    let assistant = object(
        json!({"role":"assistant","uuid":"id","content_blocks":[{"type":"thinking","thinking":"private","redacted":true},{"type":"thinking","thinking":"visible"},{"type":"text","text":"reply"}]}),
    );
    let projected = super::history::message(&assistant);
    assert_eq!(projected["reasoning_content"], "visible");
    assert_eq!(projected["content"], "reply");
    assert_eq!(default_usage()["turns"], 0);
}

pub(super) async fn integrated_services(
    storage: &crate::storage::Storage,
    agent: &crate::boundary::agent::AgentDependencies,
    wake: Arc<dyn WakeEvents>,
    ops: Arc<crate::services::ops::Ops>,
    tools: Arc<crate::tools::Tools>,
) -> (
    crate::session::IntegratedServices,
    Arc<dyn crate::boundary::Shutdown>,
) {
    let (memory, dream) = crate::services::open_memory_with_dream(
        agent.config.clone(),
        storage.memory_db.clone(),
        storage.memory_reads.clone(),
    )
    .await
    .unwrap();
    let dream = crate::services::dream::DreamService::new(
        agent.config.as_ref(),
        dream,
        agent.provider.clone(),
        agent.cache.clone(),
    )
    .unwrap();
    (
        crate::session::IntegratedServices {
            memory: None,
            wake,
            ops,
            tools,
            dream,
            aside_metrics: Arc::default(),
        },
        memory.shutdown,
    )
}

mod composed;

mod repair;

#[cfg(unix)]
mod real;

#[tokio::test]
async fn shutdown_retains_the_unconfirmed_owner_and_closes_healthy_peers() {
    let fixture = Fixture::new();
    let sessions = fixture.sessions();
    *fixture.factory.panic_at_close.lock().unwrap() = Some("close-panic".into());
    fixture.create(&sessions, "close-panic").await;
    fixture.create(&sessions, "close-healthy").await;
    let error = sessions.stop_sessions().await.unwrap_err();
    assert!(error.detail.contains("close-panic"));
    assert!(sessions.core.live("close-panic").is_some());
    assert!(sessions.core.live("close-healthy").is_none());
    assert_eq!(fixture.factory.closes.load(Ordering::Relaxed), 2);
    assert_eq!(
        sessions.stop_sessions().await.unwrap_err().detail,
        error.detail
    );
    assert_eq!(fixture.factory.closes.load(Ordering::Relaxed), 2);
}

async fn physical_archive_owner(
    paths: crate::boundary::config::Paths,
    cancel: &CancellationToken,
) -> (
    Arc<Sessions>,
    crate::storage::Storage,
    Arc<crate::services::WakeService>,
) {
    let disk = crate::storage::open(paths, cancel.child_token())
        .await
        .unwrap();
    let config = Arc::new(Config(Document::new()));
    let wake = crate::services::new_wake(config.clone(), disk.db.clone()).unwrap();
    let owner = new(SessionDependencies {
        file_store: disk.file.clone(),
        memory_store: disk.memory.clone(),
        config,
        agents: Arc::new(Factory::default()),
        memory: None,
        cache: Arc::new(Cache),
        wake: wake.clone(),
    })
    .unwrap();
    owner.install_archive_wake(wake.clone()).unwrap();
    wake.attach_sessions(owner.clone()).unwrap();
    (owner, disk, wake)
}

#[tokio::test]
async fn archive_cancellation_reopens_its_original_proof_and_rejects_the_old_ticket() {
    use crate::storage::{MoveDirection, MoveDisposition};
    let root = tempfile::tempdir().unwrap();
    let paths = crate::boundary::config::Paths {
        sessions: root.path().join("sessions"),
        core: root.path().join("core"),
    };
    let cancel = CancellationToken::new();
    let (_, disk, wake) = physical_archive_owner(paths.clone(), &cancel).await;
    let live = disk.file.claim("rollback", &cancel).await.unwrap();
    disk.file
        .save_metadata(&live, object(json!({"session_name":"rollback"})), &cancel)
        .await
        .unwrap();
    let ticket = disk
        .begin_move(&live, MoveDirection::Archive, &cancel)
        .await
        .unwrap()
        .unwrap();
    let cutoff = wake.prepare_archive_move(&ticket, &cancel).await.unwrap();
    disk.retain_move_cancellation(&ticket, &cancel)
        .await
        .unwrap();
    disk.shutdown.shutdown().await.unwrap();
    drop(disk);
    drop(wake);

    let (owner, disk, wake) = physical_archive_owner(paths, &cancel).await;
    wake.prepare_start(&cancel).await.unwrap();
    let pending = disk
        .pending_move("rollback", &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending, ticket);
    assert_eq!(
        disk.move_disposition(&ticket, &cancel).await.unwrap(),
        MoveDisposition::Cancelling
    );
    assert_eq!(
        wake.rollback_archive_cutoff(&ticket, &cancel)
            .await
            .unwrap(),
        Some(cutoff)
    );
    assert!(
        !owner
            .core
            .recover_move(&disk, &ticket, None, &cancel)
            .await
            .unwrap()
    );
    assert!(
        disk.pending_move("rollback", &cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        disk.file
            .resolve("rollback", &cancel)
            .await
            .unwrap()
            .unwrap()
            .area,
        StorageArea::Live
    );
    assert!(wake.prepare_archive_move(&ticket, &cancel).await.is_err());
    assert!(disk.settle_move(&ticket, &cancel).await.is_err());
    disk.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn installed_move_recovery_preserves_cutoff_and_restores_activity_once() {
    use crate::storage::MoveDirection;
    let root = tempfile::tempdir().unwrap();
    let paths = crate::boundary::config::Paths {
        sessions: root.path().join("sessions"),
        core: root.path().join("core"),
    };
    let cancel = CancellationToken::new();
    let (owner, disk, wake) = physical_archive_owner(paths, &cancel).await;
    let live = disk.file.claim("round-trip", &cancel).await.unwrap();
    disk.file
        .save_metadata(&live, object(json!({"session_name":"round-trip"})), &cancel)
        .await
        .unwrap();
    let ticket = disk
        .begin_move(&live, MoveDirection::Archive, &cancel)
        .await
        .unwrap()
        .unwrap();
    let cutoff = wake.prepare_archive_move(&ticket, &cancel).await.unwrap();
    let archived = disk.settle_move(&ticket, &cancel).await.unwrap().session;
    assert_eq!(wake.replay_archive_move(&ticket, &cancel).await.unwrap(), 0);
    assert!(
        owner
            .core
            .recover_move(&disk, &ticket, Some(MoveDirection::Restore), &cancel)
            .await
            .unwrap()
    );
    assert_eq!(
        wake.archive_operation_cutoff("round-trip", ticket.operation(), &cancel)
            .await
            .unwrap(),
        Some(cutoff)
    );
    assert!(
        disk.pending_move("round-trip", &cancel)
            .await
            .unwrap()
            .is_none()
    );
    let restore = disk
        .begin_move(&archived, MoveDirection::Restore, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert!(
        owner
            .core
            .recover_move(&disk, &restore, Some(MoveDirection::Restore), &cancel)
            .await
            .unwrap()
    );
    let current = disk
        .file
        .resolve("round-trip", &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.area, StorageArea::Live);
    let meta = disk
        .file
        .metadata(&current, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(str_field(&meta, "last_interaction"), restore.restore_at());
    assert!(
        owner
            .core
            .recover_move(&disk, &ticket, None, &cancel)
            .await
            .is_err()
    );
    disk.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_freeze_write_failure_with_authoritative_absence_reopens_live_session() {
    use crate::storage::{MoveDirection, MoveDisposition};
    let root = tempfile::tempdir().unwrap();
    let paths = Paths {
        sessions: root.path().join("sessions"),
        core: root.path().join("core"),
    };
    let cancel = CancellationToken::new();
    let (owner, disk, wake) = physical_archive_owner(paths.clone(), &cancel).await;
    let live = disk.file.claim("writer-denied", &cancel).await.unwrap();
    disk.file
        .save_metadata(
            &live,
            object(json!({"session_name":"writer denied"})),
            &cancel,
        )
        .await
        .unwrap();
    let reservation = wake
        .reserve_archive_preparation(&live.id, &cancel)
        .await
        .unwrap();
    let ticket = disk
        .begin_move_with_operation(
            &live,
            MoveDirection::Archive,
            reservation.operation(),
            false,
            &cancel,
        )
        .await
        .unwrap()
        .unwrap();
    reservation.retain();
    assert_eq!(
        disk.move_disposition(&ticket, &cancel).await.unwrap(),
        MoveDisposition::Prepared
    );
    let db = rusqlite::Connection::open(paths.core.join("wing.db")).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; BEGIN IMMEDIATE")
        .unwrap();
    let failure = owner
        .core
        .recover_move(&disk, &ticket, Some(MoveDirection::Archive), &cancel)
        .await
        .unwrap_err();
    assert_eq!(failure.kind, ErrorKind::Unavailable);
    assert!(
        disk.pending_move(&live.id, &cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        wake.rollback_archive_cutoff(&ticket, &cancel)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        disk.file
            .resolve(&live.id, &cancel)
            .await
            .unwrap()
            .unwrap()
            .area,
        StorageArea::Live
    );
    db.execute_batch("ROLLBACK").unwrap();
    let retry = wake
        .reserve_archive_preparation(&live.id, &cancel)
        .await
        .unwrap();
    assert_ne!(retry.operation(), ticket.operation());
    drop(retry);
    disk.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_recovery_preserves_the_original_freeze_if_reads_are_unavailable() {
    use crate::storage::{MoveDirection, MoveDisposition};
    let root = tempfile::tempdir().unwrap();
    let paths = Paths {
        sessions: root.path().join("sessions"),
        core: root.path().join("core"),
    };
    let cancel = CancellationToken::new();
    let (owner, disk, wake) = physical_archive_owner(paths.clone(), &cancel).await;
    let live = disk.file.claim("unreadable-freeze", &cancel).await.unwrap();
    disk.file
        .save_metadata(
            &live,
            object(json!({"session_name":"unreadable freeze"})),
            &cancel,
        )
        .await
        .unwrap();
    let ticket = disk
        .begin_move(&live, MoveDirection::Archive, &cancel)
        .await
        .unwrap()
        .unwrap();
    let cutoff = wake.prepare_archive_move(&ticket, &cancel).await.unwrap();
    let db = rusqlite::Connection::open(paths.core.join("wing.db")).unwrap();
    db.execute_batch("ALTER TABLE wake_archive_freezes RENAME COLUMN through_id TO hidden_cutoff")
        .unwrap();
    owner
        .core
        .recover_pending_moves(&disk, true, &cancel)
        .await
        .unwrap();
    assert!(
        owner
            .core
            .recover_move(&disk, &ticket, Some(MoveDirection::Restore), &cancel)
            .await
            .is_err()
    );
    assert_eq!(
        disk.pending_move(&live.id, &cancel).await.unwrap().unwrap(),
        ticket
    );
    assert_eq!(
        disk.move_disposition(&ticket, &cancel).await.unwrap(),
        MoveDisposition::Prepared
    );
    db.execute_batch("ALTER TABLE wake_archive_freezes RENAME COLUMN hidden_cutoff TO through_id")
        .unwrap();
    assert_eq!(
        wake.rollback_archive_cutoff(&ticket, &cancel)
            .await
            .unwrap(),
        Some(cutoff)
    );
    assert!(
        !owner
            .core
            .recover_move(&disk, &ticket, Some(MoveDirection::Restore), &cancel)
            .await
            .unwrap()
    );
    assert!(
        disk.pending_move(&live.id, &cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        wake.rollback_archive_cutoff(&ticket, &cancel)
            .await
            .unwrap(),
        Some(cutoff)
    );
    assert!(wake.prepare_archive_move(&ticket, &cancel).await.is_err());
    disk.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_sweep_only_reopens_manual_prepared_moves_without_a_freeze() {
    use crate::storage::{MoveDirection, MoveDisposition};
    let root = tempfile::tempdir().unwrap();
    let paths = Paths {
        sessions: root.path().join("sessions"),
        core: root.path().join("core"),
    };
    let cancel = CancellationToken::new();
    let (owner, disk, wake) = physical_archive_owner(paths, &cancel).await;
    let mut tickets = Vec::new();
    for id in ["not-frozen", "already-frozen"] {
        let live = disk.file.claim(id, &cancel).await.unwrap();
        disk.file
            .save_metadata(&live, object(json!({"session_name": id})), &cancel)
            .await
            .unwrap();
        let ticket = disk
            .begin_move(&live, MoveDirection::Archive, &cancel)
            .await
            .unwrap()
            .unwrap();
        tickets.push(ticket);
    }
    let [missing, frozen] = tickets.as_slice() else {
        unreachable!()
    };
    let through = wake.prepare_archive_move(frozen, &cancel).await.unwrap();
    let gate = owner.core.gate(missing.id());
    let held = gate.lock(&cancel).await.unwrap();
    owner
        .core
        .recover_pending_moves(&disk, false, &cancel)
        .await
        .unwrap();
    assert_eq!(
        disk.pending_move(missing.id(), &cancel)
            .await
            .unwrap()
            .as_ref(),
        Some(missing)
    );
    drop(held);
    owner
        .core
        .recover_pending_moves(&disk, false, &cancel)
        .await
        .unwrap();
    assert!(
        disk.pending_move(missing.id(), &cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        disk.file
            .resolve(missing.id(), &cancel)
            .await
            .unwrap()
            .unwrap()
            .area,
        StorageArea::Live
    );
    assert_eq!(
        disk.move_disposition(frozen, &cancel).await.unwrap(),
        MoveDisposition::Prepared
    );
    assert_eq!(
        wake.archive_operation_cutoff(frozen.id(), frozen.operation(), &cancel)
            .await
            .unwrap(),
        Some(through)
    );
    owner
        .core
        .recover_pending_moves(&disk, true, &cancel)
        .await
        .unwrap();
    assert!(
        disk.pending_move(frozen.id(), &cancel)
            .await
            .unwrap()
            .is_none()
    );
    disk.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn cold_open_allows_a_fifth_session_while_four_are_in_storage() {
    let f = Fixture::new();
    let sessions = f.sessions();
    for id in ["cold-a", "cold-b", "cold-c", "cold-d", "cold-peer"] {
        f.create(&sessions, id).await;
        assert!(sessions.release(id, &f.cancel).await.unwrap().0);
        let history = f.store.path(id, StorageArea::Live).join("history.jsonl");
        tokio::fs::write(
            history,
            format!("{}\n", json!({"role":"user","uuid":"seed","content":id})),
        )
        .await
        .unwrap();
    }
    let mut held = Vec::new();
    for id in ["cold-a", "cold-b", "cold-c", "cold-d"] {
        let (in_storage, release) = TestGate::install(&f.store.faults.open_gates, id);
        let cancel = f.cancel.child_token();
        let request = cancel.clone();
        let owner = sessions.clone();
        let open = tokio::spawn(async move { owner.resume(id, None, &request).await });
        tokio::time::timeout(Duration::from_secs(5), in_storage)
            .await
            .unwrap()
            .unwrap();
        held.push((id, cancel, release, open));
    }
    let gateway = composed::wire::Gateway::start(&sessions).await;
    let (status, reply) = gateway
        .post("resume", json!({"session_id":"cold-peer"}), "caller")
        .await;
    assert!(status.is_success(), "{status} {reply}");
    assert_eq!(reply["session_id"], "cold-peer");
    assert_eq!(
        sessions.get("cold-peer", &f.cancel).await.unwrap()["messages"][0]["content"],
        "cold-peer"
    );
    assert!(
        held.iter()
            .all(|(id, _, _, open)| !open.is_finished() && sessions.core.live(id).is_none())
    );
    let (id, cancel, _release, open) = held.remove(0);
    let mut archive = Box::pin(sessions.set_archived(id, true, &f.cancel));
    assert!(futures_util::poll!(&mut archive).is_pending());
    assert!(!f.store.path(id, StorageArea::Archived).exists());
    cancel.cancel();
    assert_eq!(
        open.await.unwrap().err().unwrap().kind,
        ErrorKind::Cancelled
    );
    assert_eq!(archive.await.unwrap()["changed"], true);
    assert_eq!(
        sessions
            .resume(id, None, &f.cancel)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::SessionArchived
    );
    assert_eq!(
        sessions.set_archived(id, false, &f.cancel).await.unwrap()["changed"],
        true
    );
    assert_eq!(
        sessions
            .resume(id, None, &f.cancel)
            .await
            .unwrap()
            .session_id,
        id
    );
    let (id, _, release, open) = held.remove(0);
    release
        .send(Err(error(ErrorKind::Unavailable, "injected open failure")))
        .unwrap();
    let failure = open.await.unwrap().err().unwrap();
    assert_eq!(
        (failure.kind, failure.detail.as_str()),
        (ErrorKind::Unavailable, "injected open failure")
    );
    assert!(sessions.core.live(id).is_none());
    for (id, _, release, open) in held {
        release.send(Ok(())).unwrap();
        assert_eq!(open.await.unwrap().unwrap().session_id, id);
        assert!(sessions.core.live(id).is_some());
    }
    gateway.end().await;
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn fork_allows_a_fifth_source_while_four_confirmed_prefix_reads_are_held() {
    let f = Fixture::new();
    let sessions = f.sessions();
    let ids = ["fork-a", "fork-b", "fork-c", "fork-d", "fork-peer"];
    for id in ids {
        f.create(&sessions, id).await;
        let live = sessions.core.live(id).unwrap();
        live.log
            .append(
                vec![object(json!({"role":"user","uuid":"seed","content":id}))],
                &f.cancel,
            )
            .await
            .unwrap();
    }
    let mut held = Vec::new();
    for id in &ids[..4] {
        let (entered, release) = TestGate::install(&f.store.faults.record_gates, id);
        let (owner, id, cancel) = (sessions.clone(), *id, f.cancel.child_token());
        let request = cancel.clone();
        let fork = tokio::spawn(async move { owner.fork(id, "current", &request).await });
        tokio::time::timeout(Duration::from_secs(5), entered)
            .await
            .unwrap()
            .unwrap();
        held.push((id, cancel, release, fork));
    }
    let gateway = composed::wire::Gateway::start(&sessions).await;
    let (status, reply) = gateway
        .post(
            "fork",
            json!({"source_session_id":"fork-peer","target_uuid":"current"}),
            "caller",
        )
        .await;
    assert!(status.is_success(), "{status} {reply}");
    let child = reply["session_id"].as_str().unwrap();
    assert_eq!(
        sessions.get(child, &f.cancel).await.unwrap()["messages"][0]["content"],
        "fork-peer"
    );
    assert!(held.iter().all(|(_, _, _, fork)| !fork.is_finished()));
    let (_, cancel, _release, fork) = held.remove(0);
    cancel.cancel();
    assert_eq!(fork.await.unwrap().unwrap_err().kind, ErrorKind::Cancelled);
    for (id, _, release, fork) in held {
        release.send(Ok(())).unwrap();
        let (child, _) = fork.await.unwrap().unwrap();
        assert_eq!(
            sessions.get(&child, &f.cancel).await.unwrap()["messages"][0]["content"],
            id
        );
    }
    let stored = f
        .store
        .summaries(StorageArea::Live, f.cancel.child_token())
        .await
        .unwrap();
    let rows = stored.collect::<Vec<_>>().await;
    assert!(rows.iter().all(Result::is_ok));
    assert_eq!(rows.len(), 9);
    gateway.end().await;
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn ninth_aside_completes_while_eight_in_the_same_session_are_held() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "asides").await;
    let mut held = Vec::new();
    for i in 0..8 {
        let id = format!("aside-{i}");
        let (entered, release) = TestGate::install(&f.factory.aside_gates, &id);
        let owner = sessions.clone();
        let request = context("asides", &id);
        let cancel = f.cancel.child_token();
        let job = tokio::spawn(async move { owner.aside(request, id, cancel).await });
        tokio::time::timeout(Duration::from_secs(5), entered)
            .await
            .unwrap()
            .unwrap();
        held.push((release, job));
    }
    let gateway = composed::wire::Gateway::start(&sessions).await;
    let (status, reply) = gateway
        .post(
            "aside",
            json!({"session_id":"asides","request_id":"aside-peer","content":"ninth aside"}),
            "caller",
        )
        .await;
    assert!(status.is_success(), "{status} {reply}");
    assert_eq!(reply["content"], "ninth aside");
    assert!(held.iter().all(|(_, job)| !job.is_finished()));
    for (i, (release, job)) in held.into_iter().enumerate() {
        release.send(Ok(())).unwrap();
        assert_eq!(job.await.unwrap().unwrap()["content"], format!("aside-{i}"));
    }
    assert!(
        sessions.get("asides", &f.cancel).await.unwrap()["messages"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    gateway.end().await;
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_starts_all_session_closes_before_waiting_for_any_one() {
    let f = Fixture::new();
    let sessions = f.sessions();
    *f.factory.close_barrier.lock().unwrap() = Some(Arc::new(tokio::sync::Barrier::new(18)));
    for index in 0..18 {
        f.create(&sessions, &format!("close-{index}")).await;
    }
    tokio::time::timeout(Duration::from_secs(5), sessions.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(f.factory.closes.load(Ordering::Relaxed), 18);
    assert!(sessions.core.live.lock().unwrap().is_empty());
}
