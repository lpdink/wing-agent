use std::{
    collections::{BTreeSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use chrono::Local;
use indexmap::{IndexMap, IndexSet};
use serde_json::{Value, json};
use tokio::{
    sync::{Notify, Semaphore, mpsc, watch},
    task::JoinHandle,
};

use crate::boundary::{
    CancellationToken, Document, ErrorKind, Result,
    agent::{
        Agent, AgentControl, AgentSettings, SteerBatch, SteerDisposition, TurnInbox, TurnInput,
        TurnOutcome,
    },
    event::{Audience, Event, EventSink},
    message::{InboundMessage, MessageSender},
    services::{WakeEvents, WakeSignal},
    session::SessionStatus,
    storage::{HistoryLog, SessionFiles},
};

use super::{
    Gate, Resolved, error,
    history::{History, ObservedLog},
    metadata::{default_usage, now, object, str_field},
    stream::Hub,
};
use crate::session::api::SessionListChange;

const INBOX_ITEMS: usize = 64;
// A valid 16 MiB HTTP envelope can contain nearly that much ordinary input.
const INBOX_BYTES: usize = 16 * 1024 * 1024;
const RECENT_IDS: usize = 1024;
const SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;

pub(super) type ListHub = Hub<SessionListChange, ()>;

pub(super) struct Filter {
    pub(super) client_id: String,
    pub(super) kinds: Option<BTreeSet<String>>,
}

pub(super) struct State {
    pub(super) meta: Arc<Document>,
    pub(super) settings: AgentSettings,
    pub(super) history: Arc<History>,
    pub(super) tip: Option<String>,
    pub(super) queue: VecDeque<InboundMessage>,
    pub(super) pending: IndexMap<String, (Document, usize)>,
    pending_bytes: usize,
    pub(super) preparing: Vec<String>,
    pub(super) uncertain: IndexSet<String>,
    pub(super) idle_interrupts: usize,
    pub(super) revision: u64,
    pub(super) recent: IndexSet<String>,
    pub(super) asks: IndexSet<String>,
    pub(super) text: String,
    pub(super) reasoning: String,
    pub(super) assistant: Option<Arc<Document>>,
    live_bytes: usize,
    pub(super) snapshot_overflow: bool,
    pub(super) tools: IndexMap<String, Document>,
    pub(super) timings: Document,
    pub(super) stats: Document,
    pub(super) usage: Document,
    pub(super) dirty: bool,
    pub(super) usage_revision: u64,
    pub(super) active: Option<Active>,
    pub(super) compact: Option<CancellationToken>,
    pub(super) aside: Option<CancellationToken>,
    pub(super) fenced: bool,
    pub(super) closing: bool,
    pub(super) touched: Instant,
}

pub(super) struct Active {
    pub(super) cancel: CancellationToken,
    pub(super) started: String,
    pub(super) dropped: Vec<String>,
    pub(super) interrupted: bool,
}

impl State {
    pub(super) fn new(
        meta: Document,
        settings: AgentSettings,
        history: Arc<History>,
        tip: Option<String>,
    ) -> Self {
        let mut usage = default_usage();
        if let Some(saved) = meta.get("usage").and_then(Value::as_object) {
            usage.extend(saved.clone());
        }
        Self {
            meta: Arc::new(meta),
            settings,
            history,
            tip,
            queue: VecDeque::new(),
            pending: IndexMap::new(),
            pending_bytes: 0,
            preparing: Vec::new(),
            uncertain: IndexSet::new(),
            idle_interrupts: 0,
            revision: 0,
            recent: IndexSet::new(),
            asks: IndexSet::new(),
            text: String::new(),
            reasoning: String::new(),
            assistant: None,
            live_bytes: 0,
            snapshot_overflow: false,
            tools: IndexMap::new(),
            timings: Document::new(),
            stats: Document::new(),
            usage,
            dirty: false,
            usage_revision: 0,
            active: None,
            compact: None,
            aside: None,
            fenced: false,
            closing: false,
            touched: Instant::now(),
        }
    }

    pub(super) fn status(&self) -> SessionStatus {
        if !self.asks.is_empty() {
            SessionStatus::Waiting
        } else if self.active.is_some() {
            SessionStatus::Working
        } else {
            SessionStatus::Idle
        }
    }

    pub(super) fn require_open(&self) -> Result<()> {
        if self.closing {
            return Err(error(ErrorKind::Conflict, "session is closing"));
        }
        if self.fenced {
            return Err(error(
                ErrorKind::WriteUncertain,
                "session history requires recovery",
            ));
        }
        Ok(())
    }

    pub(super) fn check_request_id(&self, request_id: &str) -> Result<()> {
        if self.uncertain.contains(request_id) {
            return Err(error(
                ErrorKind::WriteUncertain,
                "this request may already have been committed",
            ));
        }
        if self.recent.contains(request_id) || self.pending.contains_key(request_id) {
            return Err(error(
                ErrorKind::InvalidInput,
                "request_id already used in this session",
            ));
        }
        Ok(())
    }

    pub(super) fn preflight(&self, message: &InboundMessage) -> Result<()> {
        self.require_open()?;
        self.check_request_id(&message.context.request_id)?;
        if self.uncertain.len() >= RECENT_IDS {
            return Err(error(
                ErrorKind::WriteUncertain,
                "session has too many unresolved input commits",
            ));
        }
        if self.pending.len() >= INBOX_ITEMS
            || self.pending_bytes.saturating_add(input_size(message)) > INBOX_BYTES
        {
            return Err(error(ErrorKind::Overloaded, "session inbox is full"));
        }
        Ok(())
    }

    pub(super) fn enqueue(&mut self, message: InboundMessage) -> Document {
        let sender = match message.sender.unwrap_or(MessageSender::User) {
            MessageSender::User => "user",
            MessageSender::Agent => "agent",
            MessageSender::Wake => "wake",
            MessageSender::System => "system",
            MessageSender::Compaction => "compaction",
            MessageSender::Mixed => "mixed",
        };
        let view = object(
            json!({"origin_request_id":message.context.request_id,"content":message.content,
            "media":message.media,"origin_session_id":message.origin_session_id,"sender":sender}),
        );
        let bytes = input_size(&message);
        self.pending_bytes += bytes;
        self.pending
            .insert(message.context.request_id.clone(), (view.clone(), bytes));
        self.queue.push_back(message);
        view
    }

    fn remove_pending(&mut self, id: &str) {
        if let Some((_, bytes)) = self.pending.shift_remove(id) {
            self.pending_bytes -= bytes;
        }
    }

    fn take_batch(&mut self) -> Vec<InboundMessage> {
        let messages: Vec<_> = self.queue.drain(..).collect();
        self.preparing = messages
            .iter()
            .map(|message| message.context.request_id.clone())
            .collect();
        messages
    }

    pub(super) fn commit_preparing(&mut self) {
        let ids = std::mem::take(&mut self.preparing);
        for id in &ids {
            self.remove_pending(id);
        }
        self.remember(ids);
    }

    pub(super) fn remember(&mut self, ids: Vec<String>) {
        for id in ids {
            self.recent.insert(id);
            if self.recent.len() > RECENT_IDS {
                self.recent.shift_remove_index(0);
            }
        }
    }

    fn drop_preparing(&mut self) -> Vec<String> {
        let dropped = std::mem::take(&mut self.preparing);
        for id in &dropped {
            self.remove_pending(id);
        }
        dropped
    }

    pub(super) fn drop_queue(&mut self) -> Vec<String> {
        let dropped: Vec<_> = self
            .queue
            .drain(..)
            .map(|input| input.context.request_id)
            .collect();
        for id in &dropped {
            self.remove_pending(id);
        }
        dropped
    }

    pub(super) fn clear_stream(&mut self) {
        self.text.clear();
        self.reasoning.clear();
        self.assistant = None;
        self.tools.clear();
        self.timings.clear();
        self.live_bytes = 0;
        self.snapshot_overflow = false;
    }

    fn reserve_snapshot(&mut self, bytes: usize) -> bool {
        self.live_bytes = self.live_bytes.saturating_add(bytes);
        self.snapshot_overflow |= self.live_bytes > SNAPSHOT_BYTES;
        !self.snapshot_overflow
    }

    fn count(&mut self, key: &str, count: u64) {
        let previous = self
            .usage
            .get(key)
            .and_then(Value::as_u64)
            .unwrap_or_default();
        self.usage
            .insert(key.into(), previous.saturating_add(count).into());
        self.dirty = true;
        self.usage_revision = self.usage_revision.wrapping_add(1);
    }
}

fn input_size(message: &InboundMessage) -> usize {
    message.content.len()
        + message
            .media
            .iter()
            .map(|media| {
                std::mem::size_of_val(media)
                    + media.id.len()
                    + media.mime.len()
                    + media.name.as_deref().map_or(0, str::len)
            })
            .sum::<usize>()
}

struct Inbox(Arc<Mutex<State>>);
struct Batch {
    state: Arc<Mutex<State>>,
    messages: Vec<InboundMessage>,
    settled: bool,
}

#[async_trait]
impl TurnInbox for Inbox {
    async fn try_reserve(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<Option<Box<dyn SteerBatch>>> {
        let mut state = self.0.lock().unwrap();
        if cancel.is_cancelled() {
            return Err(error(ErrorKind::Cancelled, "steer cancelled"));
        }
        state.require_open()?;
        if !state.preparing.is_empty() {
            return Err(error(
                ErrorKind::Conflict,
                "an input batch is already in preparation",
            ));
        }
        let messages = state.take_batch();
        Ok((!messages.is_empty()).then(|| {
            Box::new(Batch {
                state: self.0.clone(),
                messages,
                settled: false,
            }) as Box<dyn SteerBatch>
        }))
    }
}

#[async_trait]
impl SteerBatch for Batch {
    fn messages(&self) -> &[InboundMessage] {
        &self.messages
    }
    async fn settle(mut self: Box<Self>, disposition: SteerDisposition) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        match disposition {
            SteerDisposition::Committed => state.commit_preparing(),
            SteerDisposition::Retry
                if !state
                    .active
                    .as_ref()
                    .is_some_and(|active| active.interrupted) =>
            {
                for item in self.messages.drain(..).rev() {
                    state.queue.push_front(item);
                }
                state.preparing.clear();
            }
            SteerDisposition::Retry => {
                let dropped = state.drop_preparing();
                if let Some(active) = &mut state.active {
                    active.dropped.extend(dropped);
                }
            }
            SteerDisposition::Uncertain => state.fenced = true,
        }
        self.settled = true;
        Ok(())
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        if !self.settled {
            self.state.lock().unwrap().fenced = true;
        }
    }
}

pub(super) struct Bus {
    pub(super) subscribers: Hub<Event, Filter>,
    state: Arc<Mutex<State>>,
    list: Arc<ListHub>,
    id: String,
    wake: mpsc::Sender<WakeSignal>,
}

pub(super) fn changed(hub: &ListHub, id: &str) {
    hub.publish(
        SessionListChange::Changed(id.into()),
        |_| id.len() + 32,
        |_| true,
    );
}

impl Bus {
    pub(super) fn send(&self, audience: &Audience, event: Event) {
        let kind = event.kind.clone();
        self.subscribers.publish(
            event,
            |event| document_size(&event.fields) + 128,
            |filter| match audience {
                Audience::Session => filter
                    .kinds
                    .as_ref()
                    .is_none_or(|kinds| kinds.contains(&kind)),
                Audience::Client(id) => filter.client_id == *id,
                Audience::Global => true,
            },
        );
    }
}

fn document_size(doc: &Document) -> usize {
    fn estimate(value: &Value) -> usize {
        match value {
            Value::String(text) => text.len().saturating_mul(6) + 2,
            Value::Object(doc) => document_size(doc),
            Value::Array(values) => values.iter().map(|v| estimate(v) + 1).sum::<usize>() + 2,
            _ => 32,
        }
    }
    doc.iter()
        .map(|(key, value)| key.len() * 6 + 4 + estimate(value))
        .sum::<usize>()
        + 2
}

impl EventSink for Bus {
    fn publish(&self, audience: Audience, mut event: Event) -> Result<()> {
        event.session_id = Some(self.id.clone());
        let mut state = self.state.lock().unwrap();
        state.touched = Instant::now();
        state.revision = state.revision.wrapping_add(1);
        let status = state.status();
        let ask = if event.kind == "ask" {
            let id = str_field(&event.fields, "tool_call_id")
                .filter(|id| !id.is_empty())
                .ok_or_else(|| error(ErrorKind::Internal, "Ask event missing tool_call_id"))?;
            let slot = match self.wake.try_reserve() {
                Ok(slot) => slot,
                Err(err) => {
                    let kind = match err {
                        mpsc::error::TrySendError::Full(()) => ErrorKind::Overloaded,
                        mpsc::error::TrySendError::Closed(()) => ErrorKind::Unavailable,
                    };
                    tracing::error!(session_id = self.id, request_id = %event.request_id, tool_call_id = id, ?kind, "Ask rejected before publication: wake handoff unavailable");
                    return Err(error(kind, "Ask wake handoff unavailable"));
                }
            };
            state.asks.insert(id.into());
            Some((slot, WakeSignal::Ask(event.clone())))
        } else {
            None
        };
        match event.kind.as_str() {
            "ask_settled" => {
                if let Some(id) = str_field(&event.fields, "tool_call_id") {
                    state.asks.shift_remove(id);
                }
            }
            "text" | "reasoning" => {
                if let Some(delta) = str_field(&event.fields, "content")
                    && state.reserve_snapshot(delta.len())
                {
                    let text = if event.kind == "text" {
                        &mut state.text
                    } else {
                        &mut state.reasoning
                    };
                    text.push_str(delta);
                }
            }
            "assistant_turn" if state.reserve_snapshot(document_size(&event.fields)) => {
                let mut message = object(json!({"role":"assistant","uuid":event.uuid}));
                for key in ["content_blocks", "ts"] {
                    if let Some(value) = event.fields.get(key) {
                        message.insert(key.into(), value.clone());
                    }
                }
                if event
                    .uuid
                    .as_deref()
                    .is_none_or(|id| state.history.get(id).is_none())
                {
                    state.assistant = Some(Arc::new(message));
                }
                state.tools.clear();
            }
            "tool_call_stream" if state.reserve_snapshot(document_size(&event.fields)) => {
                if let Some(id) = str_field(&event.fields, "tool_call_id") {
                    let mut fragment = state
                        .tools
                        .shift_remove(id)
                        .and_then(|doc| str_field(&doc, "args_fragment").map(str::to_owned))
                        .unwrap_or_default();
                    fragment
                        .push_str(str_field(&event.fields, "args_fragment").unwrap_or_default());
                    state.tools.insert(id.into(), object(json!({"tool_call_id":id,"tool_name":event.fields.get("tool_name"),"args_fragment":fragment})));
                }
            }
            "tool_execution_timing" if state.reserve_snapshot(document_size(&event.fields)) => {
                if let (Some(id), Some(timing)) = (
                    str_field(&event.fields, "tool_call_id"),
                    event.fields.get("timing"),
                ) {
                    state.timings.insert(id.into(), timing.clone());
                }
            }
            "context_stats" => state.stats = event.fields.clone(),
            "user_message_accepted" => {
                state.count("user_messages", 1);
                if str_field(&event.fields, "sender") == Some("user") {
                    state.count("human_messages", 1);
                }
            }
            "llm_call_metrics" => {
                state.count("llm_calls", 1);
                for key in ["prompt_tokens", "completion_tokens", "cached_tokens"] {
                    state.count(
                        key,
                        event
                            .fields
                            .get(key)
                            .and_then(Value::as_u64)
                            .unwrap_or_default(),
                    );
                }
                state.count(
                    "llm_time_ms",
                    event
                        .fields
                        .get("duration_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or_default(),
                );
            }
            "tool_call_result"
                if event
                    .fields
                    .get("duration_ms")
                    .is_some_and(|v| !v.is_null()) =>
            {
                state.count("tool_calls", 1);
                state.count(
                    "tool_time_ms",
                    event
                        .fields
                        .get("duration_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or_default(),
                );
            }
            "turn_result" | "done" | "interrupted" => {
                return Err(error(
                    ErrorKind::Internal,
                    "terminal event belongs to the session owner",
                ));
            }
            _ => {}
        }
        if status != state.status()
            || matches!(
                event.kind.as_str(),
                "user_message_committed" | "session_state_changed" | "ask_settled"
            )
        {
            changed(&self.list, &self.id);
        }
        if event.kind != "llm_call_finished" {
            self.send(&audience, event);
        }
        if let Some((slot, signal)) = ask {
            slot.send(signal);
        }
        Ok(())
    }
}

pub(super) fn event(
    id: &str,
    request: &str,
    kind: &str,
    fields: Document,
    persisted: bool,
) -> Event {
    Event {
        kind: kind.into(),
        session_id: Some(id.into()),
        request_id: if request.is_empty() {
            uuid::Uuid::new_v4().simple().to_string()
        } else {
            request.into()
        },
        created_at: Local::now().naive_local(),
        uuid: persisted.then(|| uuid::Uuid::new_v4().to_string()),
        fields,
    }
}

pub(super) struct Live {
    pub(super) stored: Resolved,
    pub(super) state: Arc<Mutex<State>>,
    pub(super) log: Arc<ObservedLog>,
    pub(super) files: Arc<dyn SessionFiles>,
    pub(super) control: Mutex<Arc<dyn AgentControl>>,
    pub(super) agent: tokio::sync::Mutex<Option<Box<dyn Agent>>>,
    pub(super) gate: Arc<Gate>,
    pub(super) feedback: Semaphore,
    pub(super) bus: Arc<Bus>,
    pub(super) stop: CancellationToken,
    pub(super) ready: Notify,
    pub(super) resources_pending: AtomicBool,
    pub(super) settled: watch::Sender<u64>,
    pub(super) worker: Mutex<Option<JoinHandle<()>>>,
    pub(super) wake_worker: Mutex<Option<JoinHandle<Result<()>>>>,
    pub(super) wake_stop: CancellationToken,
    pub(super) wake_abort: CancellationToken,
}

impl Live {
    pub(super) fn bus(
        state: Arc<Mutex<State>>,
        list: Arc<ListHub>,
        id: String,
        wake: mpsc::Sender<WakeSignal>,
    ) -> Arc<Bus> {
        Arc::new(Bus {
            subscribers: Hub::default(),
            state,
            list,
            id,
            wake,
        })
    }

    pub(super) fn id(&self) -> &str {
        &self.stored.entry.id
    }

    pub(super) fn notify_list(&self) {
        changed(&self.bus.list, self.id());
    }

    pub(super) async fn save(&self, meta: Document) -> Result<()> {
        if let Err(err) = self
            .stored
            .store
            .save_metadata(&self.stored.entry, meta.clone(), &CancellationToken::new())
            .await
        {
            if err.kind == ErrorKind::WriteUncertain {
                self.state.lock().unwrap().fenced = true;
            }
            return Err(err);
        }
        self.state.lock().unwrap().meta = Arc::new(meta);
        self.notify_list();
        Ok(())
    }

    pub(super) async fn persist_event(&self, event: &Event) -> Result<()> {
        self.log.append_event(event).await
    }

    pub(super) async fn refresh_resources(&self, cancel: &CancellationToken) -> Result<()> {
        self.resources_pending.store(true, Ordering::Release);
        if let Ok(mut guard) = self.agent.try_lock() {
            self.refresh_if_pending(&mut guard, cancel).await
        } else {
            self.ready.notify_one();
            Ok(())
        }
    }

    async fn refresh_if_pending(
        &self,
        agent: &mut Option<Box<dyn Agent>>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if self.resources_pending.swap(false, Ordering::AcqRel)
            && let Some(agent) = agent
        {
            let settings = self.state.lock().unwrap().settings.clone();
            agent.configure(settings, cancel).await?;
            *self.control.lock().unwrap() = agent.control();
        }
        Ok(())
    }

    pub(super) async fn run(self: Arc<Self>) {
        loop {
            if self.stop.is_cancelled() {
                break;
            }
            let notified = self.ready.notified();
            let mut agent_guard = self.agent.lock().await;
            if let Err(error) = self.refresh_if_pending(&mut agent_guard, &self.stop).await {
                tracing::warn!(sid = self.id(), kind = ?error.kind, "deferred prompt resource refresh failed");
            }
            let batch = {
                let mut state = self.state.lock().unwrap();
                if state.fenced
                    || state.closing
                    || state.idle_interrupts != 0
                    || state.queue.is_empty()
                    || state.compact.is_some()
                {
                    None
                } else {
                    let messages = state.take_batch();
                    let context = messages[0].context.clone();
                    let cancel = self.stop.child_token();
                    state.revision = state.revision.wrapping_add(1);
                    state.active = Some(Active {
                        cancel: cancel.clone(),
                        started: chrono::Utc::now().to_rfc3339(),
                        dropped: Vec::new(),
                        interrupted: false,
                    });
                    Some((
                        TurnInput {
                            context,
                            messages,
                            inbox: Box::new(Inbox(self.state.clone())),
                        },
                        cancel,
                    ))
                }
            };
            let Some((input, cancel)) = batch else {
                drop(agent_guard);
                tokio::select! {
                    () = self.stop.cancelled() => break,
                    () = notified => {},
                }
                continue;
            };
            self.notify_list();
            let request_id = input.context.request_id.clone();
            let Some(agent) = agent_guard.as_mut() else {
                break;
            };
            use futures_util::FutureExt;
            let outcome = match std::panic::AssertUnwindSafe(agent.run_turn(input, cancel))
                .catch_unwind()
                .await
            {
                Ok(outcome) => outcome,
                Err(_) => {
                    self.state.lock().unwrap().fenced = true;
                    tracing::error!(session_id = self.id(), "agent worker panicked");
                    Err(error(
                        ErrorKind::Internal,
                        "the session agent stopped unexpectedly",
                    ))
                }
            };
            drop(agent_guard);
            if let Some(signal) = self.finish_turn(&request_id, outcome).await {
                // Both the agent guard and the session gate have been released here.
                if self.bus.wake.send(signal).await.is_err() {
                    self.wake_failure("turn wake handoff closed before admission");
                }
            }
        }
    }

    pub(super) async fn run_wake(
        self: Arc<Self>,
        wake: Arc<dyn WakeEvents>,
        mut signals: mpsc::Receiver<WakeSignal>,
    ) -> Result<()> {
        let mut closing_result = Ok(());
        loop {
            tokio::select! {
                () = self.wake_stop.cancelled() => {
                    signals.close();
                    break;
                }
                signal = signals.recv() => {
                    let Some(signal) = signal else { return closing_result; };
                    let result = self.handoff(&*wake, signal).await;
                    if self.wake_abort.is_cancelled() { closing_result = closing_result.and(result); }
                }
            }
        }
        while let Some(signal) = signals.recv().await {
            closing_result = closing_result.and(self.handoff(&*wake, signal).await);
        }
        closing_result
    }

    fn wake_failure(&self, detail: &str) {
        tracing::error!(session_id = self.id(), %detail, "session wake handoff failed");
        self.bus.send(
            &Audience::Session,
            event(
                self.id(),
                "",
                "notice",
                object(json!({"message":detail})),
                false,
            ),
        );
    }

    async fn handoff(&self, wake: &dyn WakeEvents, signal: WakeSignal) -> Result<()> {
        let event = match &signal {
            WakeSignal::Ask(event) | WakeSignal::TurnResult(event) => event,
        };
        let (request_id, kind, uuid) = (
            event.request_id.clone(),
            event.kind.clone(),
            event.uuid.clone(),
        );
        let tool_call_id = str_field(&event.fields, "tool_call_id").map(str::to_owned);
        let handoff = wake.accept(signal, &self.wake_abort);
        tokio::pin!(handoff);
        let result = match tokio::time::timeout(Duration::from_secs(5), &mut handoff).await {
            Ok(result) => result,
            Err(_) => {
                tracing::warn!(
                    session_id = self.id(),
                    "S8 has not settled the wake handoff after five seconds"
                );
                handoff.await
            }
        };
        if let Err(err) = &result {
            tracing::error!(session_id=self.id(), %request_id, %kind, ?uuid, ?tool_call_id, %err, "wake signal rejected");
            self.wake_failure(&format!("{kind} for {request_id}: {err}"));
        }
        result
    }

    async fn finish_turn(&self, request: &str, outcome: Result<TurnOutcome>) -> Option<WakeSignal> {
        let _gate = self.gate.serial.lock().await;
        let (interrupted, mut dropped) = {
            let mut state = self.state.lock().unwrap();
            if outcome
                .as_ref()
                .is_err_and(|e| e.kind == ErrorKind::WriteUncertain)
            {
                state.fenced = true;
            }
            let interrupted = matches!(outcome, Ok(TurnOutcome::Interrupted))
                || outcome
                    .as_ref()
                    .is_err_and(|e| e.kind == ErrorKind::Cancelled);
            // An uncertain append leaves the preparing IDs fenced until authoritative recovery.
            let mut dropped = if state.fenced {
                Vec::new()
            } else {
                state.drop_preparing()
            };
            if let Some(active) = &mut state.active {
                dropped.append(&mut active.dropped);
            }
            if state.fenced {
                dropped.extend(state.drop_queue());
            }
            (interrupted, dropped)
        };
        if interrupted {
            let mut notice = event(
                self.id(),
                request,
                "interrupted",
                object(json!({"dropped_request_ids":dropped})),
                true,
            );
            let persistence = self.persist_report(&mut notice).await;
            let late = self.complete_state();
            if let Err(err) = persistence {
                self.publish_error(request, format!("could not commit interruption: {err}"));
            }
            self.bus.send(&Audience::Session, notice);
            self.report_dropped(request, late);
            self.signal_settled();
            return None;
        }
        if !dropped.is_empty() {
            let dropped = event(
                self.id(),
                request,
                "user_messages_dropped",
                object(json!({"origin_request_ids":std::mem::take(&mut dropped)})),
                false,
            );
            self.bus.send(&Audience::Session, dropped);
        }
        let outcome = match outcome {
            Ok(TurnOutcome::Settled(mut fields)) => {
                let latest = {
                    let state = self.state.lock().unwrap();
                    state.tip.as_deref().and_then(|id| state.history.get(id))
                };
                let Some(record) = latest.filter(|record| {
                    str_field(record, "type") == Some("turn_result")
                        && str_field(record, "request_id") == Some(request)
                }) else {
                    return self
                        .failed_turn(
                            request,
                            "agent settled without a committed turn_result".into(),
                        )
                        .await;
                };
                fields.shift_remove("uuid");
                let mut result = event(self.id(), request, "turn_result", fields, false);
                result.uuid = str_field(&record, "uuid").map(str::to_owned);
                if let Some(timestamp) =
                    str_field(&record, "created_at").and_then(|stamp| stamp.parse().ok())
                {
                    result.created_at = timestamp;
                }
                result
            }
            Err(err) => return self.failed_turn(request, err.to_string()).await,
            Ok(TurnOutcome::Interrupted) => unreachable!(),
        };
        self.settle_result(outcome, None).await
    }

    async fn failed_turn(&self, request: &str, detail: String) -> Option<WakeSignal> {
        let mut report = event(
            self.id(),
            request,
            "turn_result",
            object(
                json!({"subtype":"error_during_execution","is_error":true,"num_turns":0,"duration_ms":0,"errors":[detail]}),
            ),
            true,
        );
        let _ = self.persist_report(&mut report).await;
        self.settle_result(report, Some(detail)).await
    }

    async fn settle_result(
        &self,
        mut result: Event,
        mut failure: Option<String>,
    ) -> Option<WakeSignal> {
        let mut done = event(self.id(), &result.request_id, "done", Document::new(), true);
        if let Err(err) = self.persist_event(&done).await {
            let detail = format!("could not commit session done: {err}");
            tracing::error!(session_id=self.id(), %err, "session terminal persistence failed");
            done.uuid = None;
            result.uuid = None;
            result.fields.shift_remove("result");
            result
                .fields
                .insert("subtype".into(), "error_during_execution".into());
            result.fields.insert("is_error".into(), true.into());
            let errors = result.fields.entry("errors").or_insert_with(|| json!([]));
            if let Some(errors) = errors.as_array_mut() {
                errors.push(detail.clone().into());
            } else {
                *errors = json!([detail]);
            }
            failure = Some(detail);
        }
        let end = now();
        let subtype = str_field(&result.fields, "subtype").unwrap_or("success");
        let metadata = {
            let mut state = self.state.lock().unwrap();
            state.count("turns", 1);
            let mut metadata = (*state.meta).clone();
            metadata.insert("last_turn_end".into(), end.into());
            metadata.insert("last_turn_subtype".into(), subtype.into());
            metadata.insert("usage".into(), Value::Object(state.usage.clone()));
            state.meta = Arc::new(metadata.clone());
            metadata
        };
        if let Err(err) = self.save(metadata).await {
            tracing::error!(session_id = self.id(), %err, "turn metadata persistence failed");
            let detail = format!("could not commit turn metadata: {err}");
            failure =
                Some(failure.map_or_else(|| detail.clone(), |prior| format!("{prior}. {detail}")));
        } else {
            self.state.lock().unwrap().dirty = false;
        }
        let late = self.complete_state();
        self.report_dropped(&result.request_id, late);
        self.bus.send(&Audience::Session, result.clone());
        if let Some(message) = failure {
            self.publish_error(&result.request_id, message);
        }
        self.bus.send(&Audience::Session, done);
        self.signal_settled();
        Some(WakeSignal::TurnResult(result))
    }

    pub(super) async fn persist_report(&self, event: &mut Event) -> Result<()> {
        let result = self.persist_event(event).await;
        if let Err(err) = &result {
            event.uuid = None;
            tracing::error!(session_id = self.id(), kind = event.kind, %err, "session event persistence failed");
        }
        result
    }

    fn publish_error(&self, request: &str, message: String) {
        self.bus.send(
            &Audience::Session,
            event(
                self.id(),
                request,
                "error",
                object(json!({"message":message})),
                false,
            ),
        );
    }

    fn complete_state(&self) -> Vec<String> {
        let mut state = self.state.lock().unwrap();
        let dropped = state
            .active
            .take()
            .map_or_else(Vec::new, |active| active.dropped);
        state.asks.clear();
        state.clear_stream();
        state.touched = Instant::now();
        state.revision = state.revision.wrapping_add(1);
        self.notify_list();
        dropped
    }

    fn report_dropped(&self, request: &str, ids: Vec<String>) {
        if !ids.is_empty() {
            self.bus.send(
                &Audience::Session,
                event(
                    self.id(),
                    request,
                    "user_messages_dropped",
                    object(json!({"origin_request_ids":ids})),
                    false,
                ),
            );
        }
    }

    fn signal_settled(&self) {
        self.settled
            .send_modify(|version| *version = version.wrapping_add(1));
    }

    pub(super) async fn close(&self) -> Result<()> {
        self.stop.cancel();
        let dropped = {
            let mut state = self.state.lock().unwrap();
            state.closing = true;
            state.drop_queue()
        };
        if !dropped.is_empty() {
            tracing::warn!(
                session_id = self.id(),
                count = dropped.len(),
                "shutdown discarded queued session input"
            );
            self.bus.send(
                &Audience::Session,
                event(
                    self.id(),
                    "",
                    "user_messages_dropped",
                    object(json!({"origin_request_ids":dropped})),
                    false,
                ),
            );
        }
        let workers = async {
            let worker = self.worker.lock().unwrap().take();
            let joined = if let Some(worker) = worker {
                worker
                    .await
                    .map_err(|e| error(ErrorKind::Internal, format!("session worker failed: {e}")))
            } else {
                Ok(())
            };
            self.wake_stop.cancel();
            let wake_worker = self.wake_worker.lock().unwrap().take();
            let wake_result = if let Some(wake_worker) = wake_worker {
                wake_worker.await.map_err(|err| {
                    error(
                        ErrorKind::Internal,
                        format!("session wake worker failed: {err}"),
                    )
                })?
            } else {
                Ok(())
            };
            joined.and(wake_result)
        };
        tokio::pin!(workers);
        let joined = match tokio::time::timeout(Duration::from_secs(5), &mut workers).await {
            Ok(result) => result,
            Err(_) => {
                self.wake_abort.cancel();
                workers.await
            }
        };
        self.bus.subscribers.close();
        let close = if let Some(agent) = self.agent.lock().await.take() {
            agent.close().await
        } else {
            Ok(())
        };
        let sealed = self.log.seal().await;
        joined.and(close).and(sealed)
    }
}
