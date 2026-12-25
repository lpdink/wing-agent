use std::{
    collections::{BTreeSet, HashSet, VecDeque},
    ops::Deref,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use chrono::{Local, Timelike};
use indexmap::{IndexMap, IndexSet};
use serde_json::{Value, json};
use tokio::{
    sync::{Notify, OnceCell, mpsc, oneshot, watch},
    task::JoinHandle,
};

use crate::boundary::{
    CancellationToken, Document, ErrorKind, Result,
    agent::{
        Agent, AgentSettings, SteerBatch, SteerDisposition, TurnInbox, TurnInput, TurnOutcome,
    },
    event::{
        Audience, ConnectionKey, ConnectionRegistry, DeliveryFence, Event, EventAdmission,
        EventSink, SettleSubscription,
    },
    message::{InboundMessage, MessageSender},
    services::{WakeEvents, WakeSessionState},
    session::SessionStatus,
    storage::{HistoryLog, SessionFiles},
};

use super::{
    Gate, Resolved, error,
    history::{History, ObservedLog},
    metadata::{default_usage, object, str_field},
    projection::{AgentView, Snapshot},
    stream::{Hub, inline_clone},
};
use crate::session::{
    api::SessionListChange,
    wake_write::{Attempt, WakeWrite},
};

const RECENT_IDS: usize = 1024;
const STREAM_CHUNK_BYTES: usize = 32 * 1024;
pub(super) const UNCONFIRMED_TURN: &str = "error_during_execution";

pub(super) type ListHub = Hub<SessionListChange, ()>;

pub(super) struct Filter {
    pub(super) client_id: String,
    pub(super) kinds: Option<BTreeSet<String>>,
    pub(super) socket: Option<SocketFilter>,
}

#[derive(Clone)]
pub(super) struct SocketFilter {
    pub(super) key: ConnectionKey,
    pub(super) binding: uuid::Uuid,
    pub(super) active: bool,
}

impl SocketFilter {
    pub(super) fn new(key: ConnectionKey) -> Self {
        Self {
            key,
            binding: uuid::Uuid::new_v4(),
            active: false,
        }
    }
}

pub(super) struct State {
    pub(super) meta: Arc<Document>,
    pub(super) settings: AgentSettings,
    pub(super) history: Arc<History>,
    pub(super) tip: Option<String>,
    pub(super) queue: VecDeque<InboundMessage>,
    pub(super) pending: IndexMap<String, Arc<Document>>,
    pending_inputs: IndexMap<String, PendingInput>,
    pub(super) preparing: Vec<String>,
    pub(super) steer_batch: Option<SteerReceipt>,
    admitting: IndexSet<String>,
    pub(super) history_cut: Option<Option<String>>,
    pub(super) sanitize_history: bool,
    pub(super) idle_interrupts: usize,
    pub(super) recent: IndexSet<String>,
    wake_pending: usize,
    pub(super) dream_source: Option<super::dream::DreamSource>,
    pub(super) dream_generation: u64,
    pub(super) asks: IndexSet<String>,
    pub(super) text: StreamText,
    pub(super) reasoning: StreamText,
    pub(super) assistant: Option<Arc<Event>>,
    pub(super) tools: IndexMap<Arc<str>, ToolDraft>,
    pub(super) timings: Document,
    timing_started: IndexMap<String, TimingClock>,
    pub(super) stats: Stats,
    pub(super) draft_reset: u64,
    pub(super) usage: Document,
    pub(super) dirty: bool,
    pub(super) usage_revision: u64,
    pub(super) active: Option<Active>,
    pub(super) compact: Option<ControlOperation>,
    pub(super) compact_invalidated: bool,
    pub(super) compact_tool_update: bool,
    pub(super) replacing: bool,
    pub(super) settings_change_tags: bool,
    pub(super) asides: IndexMap<String, ControlOperation>,
    pub(super) fenced: bool,
    pub(super) metadata_fenced: bool,
    pub(super) apply_permission: bool,
    pub(super) tool_restriction: Option<ToolRestriction>,
    pub(super) history_marker: bool,
    pub(super) closing: bool,
    pub(super) touched: Instant,
}

pub(super) const CONTROL_TIMEOUT: Duration = Duration::from_secs(18);

#[derive(Clone)]
pub(super) struct ControlOperation {
    pub(super) cancel: CancellationToken,
    pub(super) finished: CancellationToken,
}

impl ControlOperation {
    pub(super) fn new(stop: &CancellationToken) -> Self {
        Self {
            cancel: stop.child_token(),
            finished: CancellationToken::new(),
        }
    }
}

pub(super) struct ToolRestriction {
    pub(super) refs: Vec<String>,
    pub(super) yolo: bool,
}

pub(super) struct Active {
    pub(super) cancel: CancellationToken,
    pub(super) tool_epoch: CancellationToken,
    pub(super) finished: CancellationToken,
    pub(super) started: String,
    pub(super) request: String,
    pub(super) dropped: Vec<String>,
    pub(super) interrupted: bool,
    pub(super) published_interrupt_rid: Option<String>,
    steer_terminal_error: Option<(ErrorKind, String)>,
    pub(super) finishing: bool,
}

enum InterruptionReport {
    New,
    Published(String),
}

impl Active {
    fn prepend_preparing(&mut self, mut preparing: Vec<String>) {
        preparing.append(&mut self.dropped);
        self.dropped = preparing;
    }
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
            pending_inputs: IndexMap::new(),
            preparing: Vec::new(),
            steer_batch: None,
            admitting: IndexSet::new(),
            history_cut: None,
            sanitize_history: false,
            idle_interrupts: 0,
            recent: IndexSet::new(),
            wake_pending: 0,
            dream_source: None,
            dream_generation: 0,
            asks: IndexSet::new(),
            text: StreamText::default(),
            reasoning: StreamText::default(),
            assistant: None,
            tools: IndexMap::new(),
            timings: Document::new(),
            timing_started: IndexMap::new(),
            stats: Stats::default(),
            draft_reset: 0,
            usage,
            dirty: false,
            usage_revision: 0,
            active: None,
            compact: None,
            compact_invalidated: false,
            compact_tool_update: false,
            replacing: false,
            settings_change_tags: false,
            asides: IndexMap::new(),
            fenced: false,
            metadata_fenced: false,
            apply_permission: false,
            tool_restriction: None,
            history_marker: false,
            closing: false,
            touched: Instant::now(),
        }
    }

    fn observe_tool(&mut self, event: &Arc<Event>, id: Arc<str>) {
        let draft = self.tools.entry(id).or_default();
        if str_field(&event.fields, "tool_name").is_some() {
            draft.name = Some(event.clone());
        }
        draft.fragment.append_event(event, "args_fragment");
        if event.fields.get("is_final") == Some(&Value::Bool(true)) {
            draft.is_final = true;
        }
        if event.fields.get("tool_args").is_some_and(Value::is_object) {
            draft.args = Some(event.clone());
            draft.is_final = true;
        }
    }

    pub(super) fn status(&self) -> SessionStatus {
        if !self.asks.is_empty() {
            SessionStatus::Waiting
        } else if self.active.is_some() || !self.queue.is_empty() {
            SessionStatus::Working
        } else {
            SessionStatus::Idle
        }
    }

    fn can_start_turn(&self) -> bool {
        !self.fenced
            && !self.closing
            && !self.replacing
            && self.idle_interrupts == 0
            && !self.queue.is_empty()
            && self.compact.is_none()
            && !self.compact_tool_update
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
        if self.recent.contains(request_id)
            || self.pending.contains_key(request_id)
            || self.admitting.contains(request_id)
            || self
                .steer_batch
                .as_ref()
                .is_some_and(|batch| batch.confirmed.contains(request_id))
        {
            return Err(error(
                ErrorKind::InvalidInput,
                "request_id already used in this session",
            ));
        }
        Ok(())
    }

    pub(super) fn require_input_open(&self) -> Result<()> {
        self.require_open()?;
        if self.replacing {
            return Err(error(
                ErrorKind::Conflict,
                "session agent is being replaced",
            ));
        }
        Ok(())
    }

    pub(super) fn preflight(&self, message: &InboundMessage) -> Result<()> {
        self.require_input_open()?;
        self.check_request_id(&message.context.request_id)
    }

    #[cfg(test)]
    pub(super) fn enqueue(&mut self, message: InboundMessage) {
        let view = pending_view(&message, false);
        self.enqueue_prepared(message, view);
    }

    pub(super) fn enqueue_prepared(
        &mut self,
        message: InboundMessage,
        view: PendingView,
    ) -> Option<Publication> {
        let id = message.context.request_id.clone();
        self.pending.insert(id.clone(), view.snapshot);
        self.pending_inputs.insert(id, PendingInput { wake: None });
        self.queue.push_back(message);
        view.event
    }

    fn settle_pending(&mut self, id: &str, outcome: Result<()>) {
        self.pending.shift_remove(id);
        if let Some(wake) = self
            .pending_inputs
            .shift_remove(id)
            .and_then(|input| input.wake)
        {
            let _ = wake.reply.send(outcome);
        }
    }

    fn cancel_queued_wake(&mut self, request: &str) -> bool {
        if self
            .pending_inputs
            .get(request)
            .is_none_or(|input| input.wake.is_none())
        {
            return false;
        }
        let Some(index) = self
            .queue
            .iter()
            .position(|item| item.context.request_id == request)
        else {
            return false;
        };
        self.queue.remove(index);
        self.settle_pending(
            request,
            Err(error(
                ErrorKind::Cancelled,
                "Wake canceled before input preparation",
            )),
        );
        true
    }

    fn take_batch(&mut self) -> Vec<InboundMessage> {
        self.draft_reset = 0;
        let messages: Vec<_> = self.queue.drain(..).collect();
        self.preparing = messages
            .iter()
            .map(|message| message.context.request_id.clone())
            .collect();
        messages
    }

    pub(super) fn commit_preparing(&mut self) {
        let ids = std::mem::take(&mut self.preparing);
        if let Some(batch) = &mut self.steer_batch {
            batch.confirmed.extend(ids.iter().cloned());
        }
        self.settle_confirmed_inputs(ids);
    }

    pub(super) fn begin_wake_writes(&self, ids: &[String]) -> Vec<Attempt> {
        ids.iter()
            .filter_map(|id| {
                self.pending_inputs
                    .get(id)?
                    .wake
                    .as_ref()?
                    .write
                    .as_ref()?
                    .begin()
            })
            .collect()
    }

    pub(super) fn commit_confirmed_inputs(&mut self, ids: Vec<String>) {
        if !ids.is_empty() && !self.preparing.is_empty() {
            let confirmed: HashSet<&str> = ids.iter().map(String::as_str).collect();
            if let Some(batch) = &mut self.steer_batch {
                batch.confirmed.extend(
                    self.preparing
                        .extract_if(.., |id| confirmed.contains(id.as_str())),
                );
            } else {
                self.preparing.retain(|id| !confirmed.contains(id.as_str()));
            }
        }
        self.settle_confirmed_inputs(ids);
    }

    fn settle_confirmed_inputs(&mut self, ids: Vec<String>) {
        for id in &ids {
            self.settle_pending(id, Ok(()));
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
            self.settle_pending(
                id,
                Err(error(
                    ErrorKind::Conflict,
                    "Wake input was dropped before committing",
                )),
            );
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
            self.settle_pending(
                id,
                Err(error(
                    ErrorKind::Conflict,
                    "Wake input was dropped before committing",
                )),
            );
        }
        dropped
    }

    fn remove_timing(&mut self, id: &str) {
        self.timings.shift_remove(id);
        self.timing_started.shift_remove(id);
    }

    fn observe_timing(&mut self, event: &Event) {
        let Some(id) = str_field(&event.fields, "tool_call_id") else {
            return;
        };
        let Some(timing) = event.fields.get("timing").and_then(Value::as_object) else {
            return;
        };
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.request != event.request_id)
        {
            return;
        }
        if timing.get("running").and_then(Value::as_bool) != Some(true) {
            self.remove_timing(id);
            return;
        }
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.cancel.is_cancelled())
        {
            return;
        }
        let elapsed_ms = timing
            .get("elapsed_ms")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let now = Instant::now();
        let clock = self.timing_started.entry(id.into()).or_insert(TimingClock {
            received: now,
            elapsed_ms,
        });
        if elapsed_ms > clock.elapsed(now) {
            *clock = TimingClock {
                received: now,
                elapsed_ms,
            };
        }
        let mut timing = object(json!({"running":true,"elapsed_ms":clock.elapsed(now)}));
        if let Some(timeout) = event.fields["timing"]
            .get("timeout_secs")
            .and_then(Value::as_number)
        {
            timing.insert("timeout_secs".into(), Value::Number(timeout.clone()));
        }
        self.timings.insert(id.into(), Value::Object(timing));
    }

    pub(super) fn timing_snapshot(&self) -> Document {
        let now = Instant::now();
        let mut timings = self.timings.clone();
        for (id, clock) in &self.timing_started {
            if let Some(Value::Object(timing)) = timings.get_mut(id) {
                let sample = timing
                    .get("elapsed_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or_default();
                timing.insert("elapsed_ms".into(), sample.max(clock.elapsed(now)).into());
            }
        }
        timings
    }

    pub(super) fn clear_stream(&mut self) {
        self.text = StreamText::default();
        self.reasoning = StreamText::default();
        self.assistant = None;
        self.tools.clear();
        self.timings.clear();
        self.timing_started.clear();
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

#[derive(Clone)]
pub(super) enum Stats {
    Document(Arc<Document>),
    Published(Arc<Event>),
}

impl From<Document> for Stats {
    fn from(value: Document) -> Self {
        Self::Document(Arc::new(value))
    }
}

impl Default for Stats {
    fn default() -> Self {
        Document::new().into()
    }
}

impl Deref for Stats {
    type Target = Document;

    fn deref(&self) -> &Document {
        match self {
            Self::Document(fields) => fields,
            Self::Published(event) => &event.fields,
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct ToolDraft {
    name: Option<Arc<Event>>,
    pub(super) fragment: StreamText,
    args: Option<Arc<Event>>,
    pub(super) is_final: bool,
}

impl ToolDraft {
    pub(super) fn name(&self) -> Option<&str> {
        self.name
            .as_ref()
            .and_then(|event| str_field(&event.fields, "tool_name"))
    }

    pub(super) fn arguments(&self) -> Option<&Document> {
        self.args
            .as_ref()
            .and_then(|event| event.fields.get("tool_args")?.as_object())
    }
}

#[derive(Clone)]
enum TextChunk {
    Text(Arc<str>),
    Event(Arc<Event>, &'static str),
}

impl TextChunk {
    fn as_str(&self) -> &str {
        match self {
            Self::Text(text) => text,
            Self::Event(event, field) => str_field(&event.fields, field).unwrap_or_default(),
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct StreamText {
    chunks: Vec<TextChunk>,
    tail: String,
    bytes: usize,
}

impl StreamText {
    pub(super) fn is_empty(&self) -> bool {
        self.bytes == 0
    }

    fn parts(&self) -> impl Iterator<Item = &str> {
        self.chunks
            .iter()
            .map(TextChunk::as_str)
            .chain(std::iter::once(self.tail.as_str()))
    }

    #[cfg(test)]
    pub(super) fn wire_bytes(&self) -> usize {
        2 + self
            .parts()
            .map(|text| json_string_bytes(text) - 2)
            .sum::<usize>()
    }

    pub(super) fn materialize(&self) -> String {
        let mut value = String::with_capacity(self.bytes);
        for part in self.parts() {
            value.push_str(part);
        }
        value
    }

    fn seal_tail(&mut self) {
        if !self.tail.is_empty() {
            self.chunks
                .push(TextChunk::Text(Arc::from(std::mem::take(&mut self.tail))));
        }
    }

    pub(super) fn append_event(&mut self, event: &Arc<Event>, field: &'static str) {
        let Some(text) = str_field(&event.fields, field) else {
            return;
        };
        self.bytes += text.len();
        if text.len() >= STREAM_CHUNK_BYTES {
            self.seal_tail();
            self.chunks.push(TextChunk::Event(event.clone(), field));
        } else {
            self.tail.push_str(text);
            if self.tail.len() >= STREAM_CHUNK_BYTES {
                self.seal_tail();
            }
        }
    }
}

struct PendingInput {
    wake: Option<WakeInput>,
}

struct WakeInput {
    write: Option<Arc<WakeWrite>>,
    cancel: CancellationToken,
    reply: oneshot::Sender<Result<()>>,
}

pub(super) struct PendingView {
    snapshot: Arc<Document>,
    event: Option<Publication>,
}

pub(super) fn pending_view(message: &InboundMessage, observed: bool) -> PendingView {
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
    let event = observed.then(|| {
        Publication::measure(event(
            &message.context.session_id,
            &message.context.request_id,
            "user_message_queued",
            view.clone(),
            false,
        ))
    });
    PendingView {
        snapshot: Arc::new(view),
        event,
    }
}

struct TimingClock {
    received: Instant,
    elapsed_ms: u64,
}

impl TimingClock {
    fn elapsed(&self, now: Instant) -> u64 {
        self.elapsed_ms.saturating_add(
            u64::try_from(now.duration_since(self.received).as_millis()).unwrap_or(u64::MAX),
        )
    }
}

pub(super) struct InputClaim {
    id: String,
    state: Arc<Mutex<State>>,
}

impl InputClaim {
    pub(super) fn register(owner: &Arc<Mutex<State>>, state: &mut State, id: &str) -> Self {
        state.admitting.insert(id.into());
        Self {
            id: id.into(),
            state: owner.clone(),
        }
    }
}

impl Drop for InputClaim {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap();
        state.admitting.shift_remove(&self.id);
    }
}

pub(super) struct SteerReceipt {
    pub(super) id: uuid::Uuid,
    pub(super) rejection: Option<(ErrorKind, String)>,
    // Durability and RID ownership stay with this reservation until its handle settles.
    confirmed: HashSet<String>,
}

struct Inbox(Arc<Mutex<State>>);
struct Batch {
    state: Arc<Mutex<State>>,
    id: uuid::Uuid,
    messages: Vec<InboundMessage>,
    settled: bool,
}

impl Inbox {
    fn reserve(&mut self, cancel: &CancellationToken) -> Result<Option<Box<dyn SteerBatch>>> {
        let mut state = self.0.lock().unwrap();
        if cancel.is_cancelled() {
            return Err(error(ErrorKind::Cancelled, "steer cancelled"));
        }
        state.require_open()?;
        if state.replacing
            || state
                .active
                .as_ref()
                .is_some_and(|active| active.interrupted || active.cancel.is_cancelled())
        {
            return Err(error(
                ErrorKind::Cancelled,
                "steer turn is no longer active",
            ));
        }
        if state.steer_batch.is_some() || !state.preparing.is_empty() {
            return Err(error(
                ErrorKind::Conflict,
                "an input batch is already in preparation",
            ));
        }
        let messages = state.take_batch();
        Ok((!messages.is_empty()).then(|| {
            let id = uuid::Uuid::new_v4();
            state.steer_batch = Some(SteerReceipt {
                id,
                rejection: None,
                confirmed: HashSet::new(),
            });
            Box::new(Batch {
                state: self.0.clone(),
                id,
                messages,
                settled: false,
            }) as Box<dyn SteerBatch>
        }))
    }
}

impl Batch {
    fn finish(&mut self, disposition: SteerDisposition) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        self.settled = true;
        let receipt = state
            .steer_batch
            .take_if(|batch| batch.id == self.id)
            .ok_or_else(|| {
                error(
                    ErrorKind::WriteUncertain,
                    "steer input receipt lost its reservation",
                )
            })?;
        let committed = receipt.confirmed.len();
        if committed == self.messages.len() {
            return if disposition == SteerDisposition::Committed {
                Ok(())
            } else {
                Err(error(
                    ErrorKind::Conflict,
                    "steer input is already committed",
                ))
            };
        }
        if disposition == SteerDisposition::Committed || committed != 0 {
            state.fenced = true;
            return Err(error(
                ErrorKind::WriteUncertain,
                "steer input has no observed commit",
            ));
        }
        let proven_rejection = receipt.rejection.filter(|(kind, _)| {
            !state.fenced
                && (disposition == SteerDisposition::Uncertain
                    || disposition == SteerDisposition::Retry
                        && *kind == ErrorKind::HistoryTooLarge)
        });
        if let Some(rejection) = proven_rejection {
            let dropped = state.drop_preparing();
            if let Some(active) = &mut state.active {
                active.prepend_preparing(dropped);
                active.steer_terminal_error = Some(rejection);
            }
            return Ok(());
        }
        match disposition {
            SteerDisposition::Committed => unreachable!("commit must be observed in history"),
            SteerDisposition::Retry
                if !state
                    .active
                    .as_ref()
                    .is_some_and(|active| active.interrupted) =>
            {
                let mut canceled = Vec::new();
                for item in self.messages.drain(..).rev() {
                    let id = &item.context.request_id;
                    if state
                        .pending_inputs
                        .get(id)
                        .and_then(|input| input.wake.as_ref())
                        .is_some_and(|wake| wake.cancel.is_cancelled())
                    {
                        state.settle_pending(
                            id,
                            Err(error(
                                ErrorKind::Cancelled,
                                "Wake canceled before steer retry",
                            )),
                        );
                        canceled.push(item.context.request_id);
                    } else {
                        state.queue.push_front(item);
                    }
                }
                if !canceled.is_empty()
                    && let Some(active) = &mut state.active
                {
                    canceled.reverse();
                    active.prepend_preparing(canceled);
                }
                state.preparing.clear();
            }
            SteerDisposition::Retry => {
                let dropped = state.drop_preparing();
                if let Some(active) = &mut state.active {
                    active.prepend_preparing(dropped);
                }
            }
            SteerDisposition::Uncertain => state.fenced = true,
        }
        Ok(())
    }
}

#[async_trait]
impl TurnInbox for Inbox {
    async fn try_reserve(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<Option<Box<dyn SteerBatch>>> {
        self.reserve(cancel)
    }
}

#[async_trait]
impl SteerBatch for Batch {
    fn messages(&self) -> &[InboundMessage] {
        &self.messages
    }
    async fn settle(mut self: Box<Self>, disposition: SteerDisposition) -> Result<()> {
        self.finish(disposition)
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        if !self.settled {
            let mut state = self.state.lock().unwrap();
            if state
                .steer_batch
                .take_if(|batch| batch.id == self.id)
                .is_some_and(|batch| batch.confirmed.len() != self.messages.len())
            {
                state.fenced = true;
            }
        }
    }
}

pub(super) enum Delivery {
    Event(Event),
    Refresh(Arc<Refresh>),
}

#[derive(Clone)]
pub(super) enum Publication {
    Event(Arc<Event>, bool),
    Fenced(Arc<Event>, bool, Arc<str>),
    Refresh(Arc<Refresh>),
}

impl Publication {
    pub(super) fn measure(event: Event) -> Self {
        Self::shared(Arc::new(event))
    }

    pub(super) fn shared(event: Arc<Event>) -> Self {
        let inline = inline_clone(&event);
        Self::Event(event, inline)
    }

    pub(super) fn event(&self) -> Option<(&Event, Option<&str>)> {
        match self {
            Self::Event(event, _) => Some((event, None)),
            Self::Fenced(event, _, delivery) => Some((event, Some(delivery))),
            Self::Refresh(_) => None,
        }
    }

    pub(super) fn kind(&self) -> &str {
        match self {
            Self::Event(event, _) | Self::Fenced(event, _, _) => &event.kind,
            Self::Refresh(refresh) => &refresh.event.kind,
        }
    }
}

pub(super) struct Refresh {
    event: Event,
    snapshot: Arc<Snapshot>,
    agent: Option<AgentView>,
    pub(super) frame: OnceCell<Arc<Event>>,
    #[cfg(test)]
    gate: Mutex<Option<super::tests::BlockingGate>>,
}

impl Refresh {
    pub(super) fn materialize(&self, cancel: &CancellationToken) -> Result<Arc<Event>> {
        #[cfg(test)]
        {
            let gate = self.gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.wait();
            }
        }
        if let Some(agent) = &self.agent {
            self.snapshot
                .materialize_refresh(&self.event, agent, cancel)
        } else {
            self.snapshot.materialize_rewind(&self.event, cancel)
        }
    }
}

type Control = Arc<Mutex<super::native::InstalledControl>>;
pub(super) type WakeCommit = futures_util::future::BoxFuture<'static, Result<()>>;

pub(super) struct WakeHandoff {
    event: Arc<Event>,
    ask_epoch: Option<CancellationToken>,
}

pub(super) struct Bus {
    pub(super) subscribers: Hub<Publication, Filter>,
    #[cfg(test)]
    pub(super) refresh_gate: Mutex<Option<super::tests::BlockingGate>>,
    state: Arc<Mutex<State>>,
    list: Arc<ListHub>,
    id: String,
    wake: mpsc::UnboundedSender<WakeHandoff>,
    wake_events: Arc<dyn WakeEvents>,
    ops: Option<Arc<crate::services::ops::Ops>>,
    database: Option<crate::storage::database::DatabaseReadiness>,
    control: OnceLock<Control>,
    wake_rejection: Arc<OnceLock<Arc<dyn super::WakeRejection>>>,
    done_loss: Option<Arc<OnceLock<super::native::DoneLossReporter>>>,
    ask_epoch: Mutex<CancellationToken>,
}

pub(super) fn changed(hub: &ListHub, id: &str) {
    hub.publish(SessionListChange::Changed(id.into()), |_| true);
}

impl Bus {
    pub(super) fn send(&self, audience: &Audience, event: Event) {
        self.send_shared(audience, Arc::new(event));
    }

    fn select_report(&self, event: Arc<Event>) -> Option<SettleSubscription> {
        if !self.has_recipient(&Audience::Session, &event.kind) {
            self.unobserved(&event.kind);
            return None;
        }
        let kind = event.kind.clone();
        let started = Instant::now();
        let raw = Arc::new(Publication::shared(event));
        let selected = self.subscribers.select_live(&raw, |filter| {
            Self::accepts(filter, &Audience::Session, &kind)
        });
        self.observe_publication(&kind, started);
        selected.into_work(raw)
    }

    fn send_shared(&self, audience: &Audience, event: Arc<Event>) {
        if !self.has_recipient(audience, &event.kind) {
            self.unobserved(&event.kind);
            return;
        }
        self.send_prepared(audience, Publication::shared(event));
    }

    pub(super) fn has_recipient(&self, audience: &Audience, kind: &str) -> bool {
        self.subscribers
            .has_recipient(|filter| Self::accepts(filter, audience, kind))
    }

    fn accepts(filter: &Filter, audience: &Audience, kind: &str) -> bool {
        match audience {
            Audience::Session => filter
                .kinds
                .as_ref()
                .is_none_or(|kinds| kinds.contains(kind)),
            Audience::Client(id) => filter.client_id == *id,
            Audience::Global => true,
        }
    }

    pub(super) fn install_control(&self, control: super::native::InstalledControl) -> Control {
        let control = Arc::new(Mutex::new(control));
        self.control.get_or_init(|| control.clone()).clone()
    }

    pub(super) fn refresh(&self, audience: &Audience, state: &State, event: Event) {
        if !self.has_recipient(audience, &event.kind) {
            return;
        }
        let agent = self.control.get().map_or_else(
            || AgentView::from(state.settings.tool_refs.clone()),
            |control| AgentView::capture(&control.lock().unwrap(), &state.settings),
        );
        let refresh = Arc::new(Refresh {
            event,
            snapshot: Arc::new(Snapshot::capture(state)),
            agent: Some(agent),
            frame: OnceCell::new(),
            #[cfg(test)]
            gate: Mutex::new(self.refresh_gate.lock().unwrap().take()),
        });
        self.send_prepared(audience, Publication::Refresh(refresh));
    }

    pub(super) fn refresh_current(
        &self,
        state: &State,
        request: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        const KINDS: [&str; 3] = ["context_stats", "sync_session", "branch_targets"];
        let audience = Audience::Session;
        if !KINDS.iter().any(|kind| self.has_recipient(&audience, kind)) {
            return Ok(());
        }
        let snapshot = Arc::new(Snapshot::capture_replay(state, cancel)?);
        // State fixes the cut, and one Hub publication keeps its three frames adjacent.
        let group = KINDS.map(|kind| {
            let event = event(&self.id, request, kind, Document::new(), false);
            Publication::Refresh(Arc::new(Refresh {
                event,
                snapshot: snapshot.clone(),
                agent: None,
                frame: OnceCell::new(),
                #[cfg(test)]
                gate: Mutex::default(),
            }))
        });
        let started = Instant::now();
        self.subscribers.publish_group(group, |filter, packet| {
            Self::accepts(filter, &audience, packet.kind())
        });
        for kind in KINDS {
            self.observe_publication(kind, started);
        }
        Ok(())
    }

    pub(super) fn send_admitted(&self, delivered: Event, queued: Option<Publication>) {
        let audience = Audience::Session;
        if let Some(queued) = queued {
            let started = Instant::now();
            self.subscribers.publish_group(
                [Publication::measure(delivered), queued],
                |filter, packet| Self::accepts(filter, &audience, packet.kind()),
            );
            self.observe_publication("delivered", started);
            self.observe_publication("user_message_queued", started);
        } else {
            self.send(&audience, delivered);
            self.unobserved("user_message_queued");
        }
    }

    pub(super) fn send_prepared(&self, audience: &Audience, publication: Publication) {
        let kind = publication.kind().to_owned();
        let started = Instant::now();
        self.subscribers
            .publish(publication, |filter| Self::accepts(filter, audience, &kind));
        self.observe_publication(&kind, started);
    }

    pub(super) fn unobserved(&self, kind: &str) {
        self.observe_publication(kind, Instant::now());
    }

    fn observe_publication(&self, kind: &str, started: Instant) {
        if let Some(ops) = &self.ops {
            ops.metrics.event_published(kind);
            ops.metrics.event_fanout(started.elapsed(), 0);
        }
    }
}

#[cfg(test)]
fn json_string_bytes(text: &str) -> usize {
    text.bytes().fold(2, |size, byte| {
        size + match byte {
            b'"' | b'\\' | 8 | 9 | 10 | 12 | 13 => 2,
            0..=31 => 6,
            _ => 1,
        }
    })
}

#[derive(Default)]
pub(super) struct AsideTerminal {
    pub(super) fence: Option<DeliveryFence>,
    pub(super) settle: Option<SettleSubscription>,
}

pub(super) struct AsideEvents {
    bus: Arc<Bus>,
    connections: Option<Arc<dyn ConnectionRegistry>>,
    terminal: Mutex<AsideTerminal>,
}

impl AsideEvents {
    pub(super) fn new(bus: Arc<Bus>, connections: Option<Arc<dyn ConnectionRegistry>>) -> Self {
        Self {
            bus,
            connections,
            terminal: Mutex::default(),
        }
    }

    pub(super) fn take_terminal(&self) -> AsideTerminal {
        std::mem::take(&mut *self.terminal.lock().unwrap())
    }
}

impl EventSink for AsideEvents {
    fn publish(&self, audience: Audience, event: Event) -> Result<()> {
        if event.kind != "aside_done" {
            return self.bus.publish(audience, event);
        }
        let request_id = event.request_id.clone();
        let session_id = self.bus.id.clone();
        let mut terminal = self
            .bus
            .publish_event(audience, event, self.connections.as_deref())?;
        if let Some(fence) = terminal.fence.take() {
            terminal.fence = Some(Box::pin(async move {
                if let Err(err) = fence.await {
                    tracing::warn!(%session_id, %request_id, %err, "Aside terminal delivery failed");
                }
                Ok(())
            }));
        }
        *self.terminal.lock().unwrap() = terminal;
        Ok(())
    }
}

thread_local! {
    pub(super) static NATIVE_PUBLICATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) async fn run_native_owner<T: Send + 'static>(
    name: &'static str,
    operation: &'static str,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    let (reply, result) = oneshot::channel();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _ = reply.send(work());
        })
        .map_err(|source| crate::boundary::GatewayError {
            kind: ErrorKind::Unavailable,
            detail: format!("could not start session {operation} worker: {source}"),
            source: Some(source.into()),
        })?;
    result
        .await
        .map_err(|source| crate::boundary::GatewayError {
            kind: ErrorKind::Internal,
            detail: format!("session {operation} worker stopped"),
            source: Some(source.into()),
        })
}

impl EventSink for Bus {
    fn publish(&self, audience: Audience, event: Event) -> Result<()> {
        self.publish_event(audience, event, None).map(|_| ())
    }

    fn prepare_tool_fact(&self, event: Event) -> Result<Option<EventAdmission>> {
        self.prepare_session_event(event)
    }

    fn prepare_aside_done(&self, event: Event) -> Result<Option<EventAdmission>> {
        self.prepare_session_event(event)
    }
}

impl Bus {
    fn prepare_session_event(&self, mut event: Event) -> Result<Option<EventAdmission>> {
        event.session_id = Some(self.id.clone());
        let started = Instant::now();
        let mut state = self.state.lock().unwrap();
        state.touched = started;
        let kind = event.kind.clone();
        let raw = Arc::new(Publication::shared(Arc::new(event)));
        let pending = self.subscribers.select_live(&raw, |filter| {
            Self::accepts(filter, &Audience::Session, &kind)
        });
        drop(state);
        self.observe_publication(&kind, started);
        Ok(pending.needs_encoding().then(|| -> EventAdmission {
            Box::pin(super::projection::settle(move || {
                let (event, delivery) = raw.event().unwrap();
                pending.settle(event, delivery)
            }))
        }))
    }

    fn publish_event(
        &self,
        audience: Audience,
        mut event: Event,
        connections: Option<&dyn ConnectionRegistry>,
    ) -> Result<AsideTerminal> {
        event.session_id = Some(self.id.clone());
        let event = Arc::new(event);
        let mut ask_epoch = (event.kind == "ask").then(|| self.ask_epoch.lock().unwrap());
        let mut state = self.state.lock().unwrap();
        state.touched = Instant::now();
        if event.kind == "session_history_refreshed" && event.fields.is_empty() {
            state.clear_stream();
            self.refresh(&audience, &state, Arc::unwrap_or_clone(event));
            return Ok(AsideTerminal::default());
        }
        let status = state.status();
        if let Some(epoch) = ask_epoch.as_mut() {
            let id = str_field(&event.fields, "tool_call_id")
                .filter(|id| !id.is_empty())
                .ok_or_else(|| error(ErrorKind::Internal, "Ask event missing tool_call_id"))?;
            // Handoff cannot enter Wake while this publication holds the Ask epoch lock.
            if self
                .wake
                .send(WakeHandoff {
                    event: event.clone(),
                    ask_epoch: Some((**epoch).clone()),
                })
                .is_err()
            {
                let kind = ErrorKind::Unavailable;
                tracing::error!(session_id = self.id, request_id = %event.request_id, tool_call_id = id, ?kind, "Ask rejected before publication: wake handoff unavailable");
                drop(state);
                epoch.cancel();
                **epoch = CancellationToken::new();
                let receipt = match self.wake_rejection.get() {
                    Some(port) => port.rejected_ask(&event, kind),
                    None => self.wake_events.report_rejected_ask(&self.id),
                };
                if let Err(err) = receipt {
                    tracing::error!(session_id=self.id,%err,"could not settle rejected Ask with Wake");
                }
                return Err(error(kind, "Ask wake handoff unavailable"));
            }
            state.asks.insert(id.into());
        }
        match event.kind.as_str() {
            "tool_call" | "tool_call_stream" => {
                if let Some(id) = str_field(&event.fields, "tool_call_id") {
                    state.observe_tool(&event, Arc::from(id));
                }
            }
            "assistant_turn" => {
                state.clear_stream();
                if state
                    .active
                    .as_ref()
                    .is_some_and(|active| active.request == event.request_id)
                {
                    state.assistant = Some(event.clone());
                }
            }
            "context_stats" => state.stats = Stats::Published(event.clone()),
            "ask_settled" => {
                if let Some(ops) = &self.ops
                    && let Some(settlement) = str_field(&event.fields, "state")
                {
                    ops.metrics.ask_settled(settlement);
                }
                if let Some(id) = str_field(&event.fields, "tool_call_id") {
                    state.asks.shift_remove(id);
                }
            }
            "text" | "reasoning" => {
                let text = if event.kind == "text" {
                    &mut state.text
                } else {
                    &mut state.reasoning
                };
                text.append_event(&event, "content");
            }
            "tool_execution_timing" => state.observe_timing(&event),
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
            "tool_call_result" => {
                if let Some(id) = str_field(&event.fields, "tool_call_id") {
                    state.remove_timing(id);
                }
                if let Some(duration) = event.fields.get("duration_ms").and_then(Value::as_u64) {
                    state.count("tool_calls", 1);
                    state.count("tool_time_ms", duration);
                }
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
        if matches!(audience, Audience::Session)
            && let Some(ops) = &self.ops
        {
            let durable = self
                .database
                .as_ref()
                .is_none_or(|database| database.is_ready());
            ops.observe_agent_event(&event, durable);
        }
        if event.kind == "llm_call_finished" {
            return Ok(AsideTerminal::default());
        }
        if !self.has_recipient(&audience, &event.kind) {
            self.unobserved(&event.kind);
            return Ok(AsideTerminal::default());
        }
        if let Some(connections) = connections.filter(|_| event.kind == "aside_done") {
            let inline = inline_clone(&event);
            let event = Arc::unwrap_or_clone(event);
            let kind = event.kind.clone();
            let started = Instant::now();
            let (fence, settle) =
                self.subscribers
                    .publish_aside(event, inline, Some(connections), |filter| {
                        Self::accepts(filter, &audience, &kind)
                    });
            self.observe_publication(&kind, started);
            let fence = fence.unwrap_or_else(|err| {
                tracing::warn!(session_id = %self.id, %err, "Aside terminal receipt unavailable");
                None
            });
            Ok(AsideTerminal { fence, settle })
        } else if NATIVE_PUBLICATION.get() && event.kind != "ask" {
            let started = Instant::now();
            let pending = self
                .subscribers
                .select_live(&Arc::new(Publication::shared(event.clone())), |filter| {
                    Self::accepts(filter, &audience, &event.kind)
                });
            drop(state);
            let _ = pending.settle(&event, None);
            self.observe_publication(&event.kind, started);
            Ok(AsideTerminal::default())
        } else {
            self.send_prepared(&audience, Publication::shared(event));
            Ok(AsideTerminal::default())
        }
    }
}

pub(super) fn event(
    id: &str,
    request: &str,
    kind: &str,
    fields: Document,
    persisted: bool,
) -> Event {
    let local = Local::now().naive_local();
    let created_at = local
        .with_nanosecond(local.nanosecond() / 1000 * 1000)
        .unwrap_or(local);
    Event {
        kind: kind.into(),
        session_id: Some(id.into()),
        request_id: if request.is_empty() {
            uuid::Uuid::new_v4().simple().to_string()
        } else {
            request.into()
        },
        created_at,
        uuid: persisted.then(|| uuid::Uuid::new_v4().to_string()),
        fields,
    }
}

pub(super) struct Live {
    pub(super) stored: Resolved,
    pub(super) state: Arc<Mutex<State>>,
    pub(super) log: Arc<ObservedLog>,
    pub(super) files: Arc<dyn SessionFiles>,
    pub(super) control: Control,
    pub(super) agent: Arc<tokio::sync::Mutex<Option<Box<dyn Agent>>>>,
    pub(super) gate: Arc<Gate>,
    pub(super) bus: Arc<Bus>,
    pub(super) stop: CancellationToken,
    pub(super) ready: Notify,
    pub(super) worker: Mutex<Option<JoinHandle<()>>>,
    pub(super) wake_worker: Mutex<Option<JoinHandle<Result<()>>>>,
    pub(super) wake_stop: CancellationToken,
    pub(super) wake_abort: CancellationToken,
    pub(super) settings_changed: watch::Sender<()>,
    pub(super) dream: Mutex<Option<super::dream::DreamAttachment>>,
    pub(super) ops: Option<Arc<crate::services::ops::Ops>>,
}

impl Live {
    pub(super) fn bus(
        core: &super::Core,
        state: Arc<Mutex<State>>,
        id: String,
        wake: mpsc::UnboundedSender<WakeHandoff>,
    ) -> Arc<Bus> {
        Arc::new(Bus {
            subscribers: Hub::default(),
            #[cfg(test)]
            refresh_gate: Mutex::default(),
            state,
            list: core.list.clone(),
            id,
            wake,
            wake_events: core.deps.wake.clone(),
            ops: core.bridges.ops.clone(),
            database: core
                .native
                .as_ref()
                .map(|native| native.storage.database_readiness()),
            control: OnceLock::new(),
            wake_rejection: core.wake_rejection.clone(),
            done_loss: core.native.as_ref().map(|native| native.done_loss.clone()),
            ask_epoch: Mutex::default(),
        })
    }

    pub(super) fn id(&self) -> &str {
        &self.stored.entry.id
    }

    pub(super) fn notify_list(&self) {
        changed(&self.bus.list, self.id());
    }

    pub(super) async fn save(&self, meta: Document) -> Result<()> {
        self.write_metadata(&meta).await?;
        self.state.lock().unwrap().meta = Arc::new(meta);
        self.notify_list();
        Ok(())
    }

    pub(super) async fn write_metadata(&self, meta: &Document) -> Result<()> {
        self.gate.check_generation(self.stored.generation())?;
        {
            let state = self.state.lock().unwrap();
            if state.metadata_fenced {
                return Err(error(
                    ErrorKind::WriteUncertain,
                    "session metadata requires recovery",
                ));
            }
        }
        if let Err(err) = self
            .stored
            .store
            .save_metadata(&self.stored.entry, meta.clone(), &CancellationToken::new())
            .await
        {
            if err.kind == ErrorKind::WriteUncertain {
                let dropped = {
                    let mut state = self.state.lock().unwrap();
                    state.fenced = true;
                    state.metadata_fenced = true;
                    state.dirty = true;
                    if state.active.is_none() {
                        state.drop_queue()
                    } else {
                        Vec::new()
                    }
                };
                self.log.fence_metadata().await;
                self.report_dropped("", dropped);
            }
            return Err(err);
        }
        Ok(())
    }

    pub(super) async fn persist_event(&self, event: &Event) -> Result<()> {
        self.log.append_event(event).await
    }

    pub(super) async fn flush_during_turns(&self) {
        let interval = Duration::from_secs(10);
        let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                () = self.stop.cancelled() => return,
                _ = timer.tick() => {}
            }
            if let Ok(_gate) = self.gate.serial.try_lock() {
                let flush = {
                    let state = self.state.lock().unwrap();
                    state.active.is_some() && state.dirty && !state.fenced && !state.closing
                };
                if flush && let Err(err) = super::operations::flush(self).await {
                    tracing::warn!(session_id=self.id(), %err, "in-flight session usage flush failed");
                }
            }
        }
    }

    pub(super) async fn run(self: Arc<Self>, core: std::sync::Weak<super::Core>) {
        loop {
            if self.stop.is_cancelled() {
                break;
            }
            let notified = self.ready.notified();
            let ready = self.state.lock().unwrap().can_start_turn();
            let mut agent_guard = None;
            if ready {
                let mut writer = self.agent.clone().lock_owned().await;
                if let Some(agent) = writer.as_mut() {
                    self.install_prepared_resources(agent.as_mut()).await;
                }
                agent_guard = Some(writer);
            } else if let Ok(mut writer) = self.agent.try_lock()
                && let Some(agent) = writer.as_mut()
            {
                self.install_prepared_resources(agent.as_mut()).await;
            }
            let settings_gate = if agent_guard.is_some() {
                match self.gate.serial.clone().try_lock_owned() {
                    Ok(gate) => Some(gate),
                    Err(_) => {
                        drop(agent_guard);
                        tokio::select! {
                            () = self.stop.cancelled() => break,
                            _ = self.gate.serial.lock() => continue,
                        }
                    }
                }
            } else {
                None
            };
            let batch = {
                let mut state = self.state.lock().unwrap();
                if agent_guard.is_none() || self.stop.is_cancelled() || !state.can_start_turn() {
                    None
                } else {
                    if let Some(dream) = self.dream_session_at(state.dream_generation) {
                        dream.start_turn();
                    }
                    let messages = state.take_batch();
                    let context = messages[0].context.clone();
                    let cancel = self.stop.child_token();
                    let finished = CancellationToken::new();
                    state.active = Some(Active {
                        cancel: cancel.clone(),
                        tool_epoch: cancel.child_token(),
                        finished: finished.clone(),
                        started: chrono::Utc::now().to_rfc3339(),
                        request: context.request_id.clone(),
                        dropped: Vec::new(),
                        interrupted: false,
                        published_interrupt_rid: None,
                        steer_terminal_error: None,
                        finishing: false,
                    });
                    Some((
                        TurnInput {
                            context,
                            messages,
                            inbox: Box::new(Inbox(self.state.clone())),
                        },
                        cancel,
                        finished,
                    ))
                }
            };
            let Some((input, cancel, finished)) = batch else {
                drop(agent_guard);
                drop(settings_gate);
                tokio::select! {
                    () = self.stop.cancelled() => break,
                    () = notified => {},
                }
                continue;
            };
            self.notify_list();
            let request_id = input.context.request_id.clone();
            let Some(mut writer) = agent_guard else {
                break;
            };
            if writer.is_none() {
                break;
            }
            use futures_util::FutureExt;
            use tracing::Instrument;
            let live = self.clone();
            let span = crate::services::ops::session_span(self.id(), Some(&request_id));
            let runtime = tokio::runtime::Handle::current();
            let owner = core.upgrade();
            let turn_owner = owner.clone();
            let rid = request_id.clone();
            // The synchronous event sink runs on this turn's native thread, with no shared CPU queue.
            let run = run_native_owner("wing-owner-turn", "turn", move || {
                runtime.block_on(async {
                    let agent = writer.as_mut().unwrap();
                    let outcome =
                        std::panic::AssertUnwindSafe(super::native::with_owner(&live, async {
                            let settings = {
                                let mut state = live.state.lock().unwrap();
                                std::mem::take(&mut state.apply_permission)
                                    .then(|| state.settings.clone())
                            };
                            if let Some(settings) = settings {
                                if let Err(err) = agent.configure(settings, &cancel).await {
                                    live.state.lock().unwrap().apply_permission = true;
                                    return Err(err);
                                }
                                live.control.lock().unwrap().port = agent.control();
                            }
                            drop(settings_gate);
                            NATIVE_PUBLICATION.set(true);
                            agent.run_turn(input, cancel).await
                        }))
                        .catch_unwind()
                        .instrument(span)
                        .await;
                    let outcome = outcome.unwrap_or_else(|_| {
                        live.state.lock().unwrap().fenced = true;
                        tracing::error!(session_id = live.id(), "agent worker panicked");
                        Err(error(
                            ErrorKind::Internal,
                            "the session agent stopped unexpectedly",
                        ))
                    });
                    live.install_prepared_resources(agent.as_mut()).await;
                    live.mark_finishing();
                    drop(writer);
                    let mut reports = Vec::new();
                    let signal = live
                        .finish_turn(&rid, outcome, turn_owner.as_deref(), &mut reports)
                        .await;
                    for report in reports {
                        report();
                    }
                    signal
                })
            })
            .await;
            let signal = match run {
                Ok(signal) => signal,
                Err(error) => {
                    self.mark_finishing();
                    let mut reports = Vec::new();
                    let signal = self
                        .finish_turn(&request_id, Err(error), owner.as_deref(), &mut reports)
                        .await;
                    if !reports.is_empty() {
                        let _ = super::projection::settle(move || {
                            for report in reports {
                                report();
                            }
                            Ok(())
                        })
                        .await;
                    }
                    signal
                }
            };
            finished.cancel();
            if let Some(handoff) = signal
                && let Err(rejected) = self.bus.wake.send(handoff)
            {
                let result = rejected.0.event;
                if let Some(report) = self.bus.done_loss.as_ref().and_then(|slot| slot.get())
                    && let Err(err) = report(&result)
                {
                    tracing::error!(session_id = self.id(), request_id = result.request_id, %err,
                        "confirmed turn Wake loss could not be settled");
                }
                self.state.lock().unwrap().wake_pending -= 1;
                self.wake_failure("turn wake handoff closed before admission");
            }
        }
    }

    pub(super) async fn run_wake(
        self: Arc<Self>,
        wake: Arc<dyn WakeEvents>,
        mut signals: mpsc::UnboundedReceiver<WakeHandoff>,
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
                    if self.wake_abort.is_cancelled() || (self.stop.is_cancelled() && result.as_ref().is_err_and(|err| {
                        matches!(err.kind, ErrorKind::Unavailable | ErrorKind::WriteUncertain)
                    })) {
                        closing_result = closing_result.and(result);
                    }
                }
            }
        }
        while let Some(signal) = signals.recv().await {
            closing_result = closing_result.and(self.handoff(&*wake, signal).await);
        }
        closing_result
    }

    pub(super) async fn install_prepared_resources(&self, agent: &mut dyn Agent) {
        if let Err(error) = agent.apply_resource_refresh(&self.stop).await {
            self.resource_failure(&error);
        }
    }

    pub(super) fn resource_failure(&self, error: &crate::boundary::GatewayError) {
        tracing::warn!(session_id = self.id(), kind = ?error.kind, "session resource refresh failed");
        self.bus.send(
            &Audience::Session,
            event(
                self.id(),
                "",
                "notice",
                object(json!({"message": "Could not refresh live session prompt resources"})),
                false,
            ),
        );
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

    pub(super) fn wake_commit_receipt(
        self: &Arc<Self>,
        state: &mut State,
        request: &str,
        cancel: CancellationToken,
        write: Option<Arc<WakeWrite>>,
    ) -> WakeCommit {
        let (reply, mut receipt) = oneshot::channel();
        state
            .pending_inputs
            .get_mut(request)
            .expect("Wake was queued before receipt installation")
            .wake = Some(WakeInput {
            write,
            cancel: cancel.clone(),
            reply,
        });
        let request = request.to_owned();
        let owner = Arc::downgrade(self);
        Box::pin(async move {
            let result = tokio::select! {
                biased;
                result = &mut receipt => result,
                () = cancel.cancelled() => {
                    if let Some(owner) = owner.upgrade()
                        && owner.state.lock().unwrap().cancel_queued_wake(&request)
                    {
                        owner.report_dropped(&request, vec![request.clone()]);
                        owner.notify_list();
                    }
                    receipt.await
                }
            };
            result.map_err(|_| {
                error(
                    ErrorKind::Unavailable,
                    "Wake input owner closed before settlement",
                )
            })?
        })
    }

    pub(super) fn wake_state(&self) -> WakeSessionState {
        let state = self.state.lock().unwrap();
        let running = !state.closing
            && !state.fenced
            && (state.replacing
                || state.active.is_some()
                || !state.queue.is_empty()
                || !state.asks.is_empty());
        WakeSessionState::Live {
            will_run_again: running || state.wake_pending != 0,
        }
    }

    async fn handoff(&self, wake: &dyn WakeEvents, handoff: WakeHandoff) -> Result<()> {
        let WakeHandoff { event, ask_epoch } = handoff;
        let (request_id, kind, uuid) = (
            event.request_id.clone(),
            event.kind.clone(),
            event.uuid.clone(),
        );
        let tool_call_id = str_field(&event.fields, "tool_call_id").map(str::to_owned);
        let handoff = async {
            if let Some(epoch) = ask_epoch {
                let current = || !epoch.is_cancelled();
                let event = tokio::select! {
                    biased;
                    () = epoch.cancelled() => return Ok(()),
                    event = super::stream::clone_event(event) => event?,
                };
                let accept = wake.accept_ask(event, &self.wake_abort, &current);
                tokio::pin!(accept);
                let can_revoke_inflight = self.bus.wake_rejection.get().is_some();
                let mut started = false;
                let admitted = std::future::poll_fn(|cx| {
                    let _ordering = self.bus.ask_epoch.lock().unwrap();
                    if epoch.is_cancelled() && (can_revoke_inflight || !started) {
                        return std::task::Poll::Ready(Ok(()));
                    }
                    started = true;
                    accept.as_mut().poll(cx)
                });
                if !can_revoke_inflight {
                    return admitted.await;
                }
                return tokio::select! {
                    biased;
                    () = epoch.cancelled() => Ok(()),
                    result = admitted => result,
                };
            }
            let event = match super::stream::clone_event(event).await {
                Ok(event) => event,
                Err(err) => {
                    self.state.lock().unwrap().wake_pending -= 1;
                    return Err(err);
                }
            };
            let mut pending = true;
            let mut transferred = || {
                if std::mem::take(&mut pending) {
                    self.state.lock().unwrap().wake_pending -= 1;
                }
            };
            let result = wake
                .accept_done(event, &self.wake_abort, &mut transferred)
                .await;
            transferred();
            result
        };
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

    fn mark_finishing(&self) {
        if let Some(active) = &mut self.state.lock().unwrap().active {
            active.finishing = true;
        }
    }

    async fn finish_turn(
        self: &Arc<Self>,
        request: &str,
        mut outcome: Result<TurnOutcome>,
        core: Option<&super::Core>,
        reports: &mut Vec<SettleSubscription>,
    ) -> Option<WakeHandoff> {
        let mut gate = self.gate.serial.lock().await;
        let asides = {
            let state = self.state.lock().unwrap();
            if state
                .active
                .as_ref()
                .is_some_and(|active| active.interrupted)
            {
                state
                    .asides
                    .values()
                    .filter(|aside| aside.cancel.is_cancelled())
                    .map(|aside| aside.finished.clone())
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            }
        };
        if !asides.is_empty() {
            drop(gate);
            let settled =
                futures_util::future::join_all(asides.iter().map(CancellationToken::cancelled));
            if tokio::time::timeout(CONTROL_TIMEOUT, settled)
                .await
                .is_err()
            {
                tracing::warn!(
                    session_id = self.id(),
                    request,
                    "interrupted aside did not settle before turn completion"
                );
            }
            gate = self.gate.serial.lock().await;
        }
        let _gate = gate;
        let (interrupted, mut dropped, renew) = {
            let mut state = self.state.lock().unwrap();
            let rejected = state
                .active
                .as_mut()
                .and_then(|active| active.steer_terminal_error.take());
            let renew = !state.fenced && rejected.is_some() && self.log.tracked.is_some();
            if !state.fenced
                && outcome
                    .as_ref()
                    .is_err_and(|err| err.kind == ErrorKind::WriteUncertain)
                && let Some((kind, detail)) = rejected
            {
                outcome = Err(error(kind, detail));
            }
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
            // A truly uncertain append keeps the preparing IDs fenced until authoritative recovery.
            let fenced = state.fenced;
            let mut dropped = if fenced {
                state.drop_queue()
            } else {
                state.drop_preparing()
            };
            if let Some(active) = &mut state.active
                && (active.interrupted || interrupted)
            {
                if fenced {
                    active.dropped.append(&mut dropped);
                } else {
                    active.prepend_preparing(std::mem::take(&mut dropped));
                }
            }
            (interrupted, dropped, renew)
        };
        self.log.fence_unproven().await;
        if renew
            && !self.stop.is_cancelled()
            && let Some(core) = core
            && let Err(err) = core.renew_after_rejected_steer(self).await
        {
            let mut state = self.state.lock().unwrap();
            state.fenced = true;
            dropped.extend(state.drop_queue());
            tracing::warn!(session_id = self.id(), %err, "could not renew agent after a rejected steer");
        }
        if interrupted {
            let (late, interrupt) = self.complete_state(false);
            dropped.extend(late);
            self.confirm_interruption(
                request,
                dropped,
                &interrupt.unwrap_or(InterruptionReport::New),
            )
            .await;
            self.refresh_fenced(request);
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
        match outcome {
            Ok(TurnOutcome::Settled(fields)) => {
                let latest = {
                    let state = self.state.lock().unwrap();
                    state.tip.as_deref().and_then(|id| state.history.get(id))
                };
                let Some(record) =
                    latest.filter(|record| terminals::matches_turn(self.id(), request, record))
                else {
                    return self
                        .failed_turn(
                            request,
                            "agent settled without a committed turn_result".into(),
                            reports,
                        )
                        .await;
                };
                match terminals::settled(self.id(), request, &record, fields) {
                    Ok((result, report)) => self.settle_result(result, report, reports).await,
                    Err(err) => {
                        self.report_failed_turn(request, err.detail, false, reports)
                            .await
                    }
                }
            }
            Err(err) => self.failed_turn(request, err.to_string(), reports).await,
            Ok(TurnOutcome::Interrupted) => unreachable!(),
        }
    }

    async fn failed_turn(
        &self,
        request: &str,
        detail: String,
        reports: &mut Vec<SettleSubscription>,
    ) -> Option<WakeHandoff> {
        self.report_failed_turn(request, detail, true, reports)
            .await
    }

    async fn report_failed_turn(
        &self,
        request: &str,
        detail: String,
        persist: bool,
        reports: &mut Vec<SettleSubscription>,
    ) -> Option<WakeHandoff> {
        let mut report = event(
            self.id(),
            request,
            "turn_result",
            object(
                json!({"subtype":"error_during_execution","is_error":true,"num_turns":0,"duration_ms":0,"errors":[detail]}),
            ),
            persist,
        );
        if persist {
            let _ = self.persist_report(&mut report).await;
        }
        self.settle_result(
            report,
            Some(terminals::error_event(self.id(), request, detail)),
            reports,
        )
        .await
    }

    async fn settle_result(
        &self,
        result: Event,
        mut report: Option<Event>,
        reports: &mut Vec<SettleSubscription>,
    ) -> Option<WakeHandoff> {
        if let Some(event) = &mut report {
            let _ = self.persist_report(event).await;
        }
        let mut settlement_error = None;
        let mut done = event(self.id(), &result.request_id, "done", Document::new(), true);
        if let Err(err) = self.persist_event(&done).await {
            let detail = format!("could not commit session done: {err}");
            tracing::error!(session_id=self.id(), %err, "session terminal persistence failed");
            done.uuid = None;
            let mut diagnostic = terminals::error_event(self.id(), &result.request_id, detail);
            diagnostic.uuid = None;
            settlement_error = Some(diagnostic);
        }
        let confirmed = result.uuid.is_some();
        let wake_eligible = confirmed && done.uuid.is_some();
        let result = if wake_eligible {
            result
        } else {
            let detail = settlement_error
                .as_ref()
                .or(report.as_ref())
                .and_then(|err| str_field(&err.fields, "message"))
                .unwrap_or("could not confirm session turn_result");
            terminals::unconfirmed(result, detail)
        };
        let result = Arc::new(result);
        let subtype = str_field(&result.fields, "subtype").unwrap_or("success");
        let (metadata, usage_revision) = {
            let mut state = self.state.lock().unwrap();
            if confirmed {
                state.count("turns", 1);
            }
            let mut metadata = (*state.meta).clone();
            metadata.insert(
                "last_turn_end".into(),
                result
                    .created_at
                    .format("%Y-%m-%dT%H:%M:%S%.6f")
                    .to_string()
                    .into(),
            );
            metadata.insert("last_turn_subtype".into(), subtype.into());
            metadata.insert("usage".into(), Value::Object(state.usage.clone()));
            state.meta = Arc::new(metadata.clone());
            (metadata, state.usage_revision)
        };
        if let Err(err) = self.save(metadata).await {
            tracing::error!(session_id = self.id(), %err, "turn metadata persistence failed");
            self.bus.send(
                &Audience::Session,
                event(
                    self.id(),
                    &result.request_id,
                    "notice",
                    object(json!({"message":format!("could not commit turn metadata: {err}")})),
                    false,
                ),
            );
        } else {
            let mut state = self.state.lock().unwrap();
            if state.usage_revision == usage_revision {
                state.dirty = false;
            }
        }
        let (late, interrupted) = self.complete_state(wake_eligible);
        self.report_dropped(&result.request_id, late.clone());
        for event in std::iter::once(result.clone()).chain(
            [report, settlement_error, Some(done)]
                .into_iter()
                .flatten()
                .map(Arc::new),
        ) {
            if let Some(settle) = self.bus.select_report(event) {
                reports.push(settle);
            }
        }
        if let Some(report) = interrupted.as_ref() {
            self.confirm_interruption(&result.request_id, late, report)
                .await;
        }
        self.refresh_fenced(&result.request_id);
        if confirmed && let Some(ops) = &self.ops {
            let elapsed = result
                .fields
                .get("duration_ms")
                .and_then(Value::as_u64)
                .map(Duration::from_millis);
            let rounds = result
                .fields
                .get("num_turns")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            ops.metrics.turn_completed(subtype, elapsed, rounds);
        }
        let span = crate::services::ops::session_span(self.id(), Some(&result.request_id));
        span.in_scope(|| tracing::info!(subtype, "Session turn settled"));
        if confirmed
            && subtype == "success"
            && interrupted.is_none()
            && let Some(dream) = self.dream_session()
        {
            let idle = {
                let state = self.state.lock().unwrap();
                !state.closing
                    && !state.fenced
                    && state.queue.is_empty()
                    && state.preparing.is_empty()
                    && !state.compact_tool_update
                    && state.compact.is_none()
                    && state.idle_interrupts == 0
                    && !self.stop.is_cancelled()
            };
            if idle {
                dream.enter_idle();
            }
        }
        wake_eligible.then_some(WakeHandoff {
            event: result,
            ask_epoch: None,
        })
    }

    async fn confirm_interruption(
        &self,
        work_rid: &str,
        ids: Vec<String>,
        report: &InterruptionReport,
    ) {
        let request = match report {
            InterruptionReport::New => "",
            InterruptionReport::Published(request) => request,
        };
        let mut notice = self.interruption_event(request, ids, true);
        if let Err(err) = self.persist_report(&mut notice).await {
            self.publish_error(work_rid, format!("could not commit interruption: {err}"));
        }
        if matches!(report, InterruptionReport::New) {
            self.bus.send(&Audience::Session, notice);
            if let Some(ops) = &self.ops {
                ops.metrics.interrupted();
            }
        }
    }

    pub(super) fn stalled_interruption_event(&self, active: &mut Active) -> Event {
        if let Some(ops) = &self.ops {
            ops.metrics
                .error(crate::services::ops::ErrorSignal::Worker("undead"));
        }
        tracing::warn!(
            session_id = self.id(),
            request_id = active.request,
            "interrupted session worker still owns its turn"
        );
        let notice = self.interruption_event("", active.dropped.clone(), false);
        active.published_interrupt_rid = Some(notice.request_id.clone());
        notice
    }

    pub(super) fn interruption_event(
        &self,
        request: &str,
        ids: Vec<String>,
        persisted: bool,
    ) -> Event {
        event(
            self.id(),
            request,
            "interrupted",
            object(json!({"dropped_request_ids":ids})),
            persisted,
        )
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

    fn refresh_fenced(&self, request: &str) {
        let state = self.state.lock().unwrap();
        if state.fenced {
            let frame = event(
                self.id(),
                request,
                "session_history_refreshed",
                Document::new(),
                false,
            );
            self.bus.refresh(&Audience::Session, &state, frame);
        }
    }

    fn complete_state(&self, will_handoff: bool) -> (Vec<String>, Option<InterruptionReport>) {
        let mut state = self.state.lock().unwrap();
        state.wake_pending += usize::from(will_handoff);
        let (mut dropped, interrupted) = state.active.take().map_or_else(
            || (Vec::new(), None),
            |active| {
                if active.published_interrupt_rid.is_some() {
                    tracing::info!(
                        session_id = self.id(),
                        request_id = active.request,
                        "interrupted session worker retired its turn"
                    );
                }
                (
                    active.dropped,
                    active.interrupted.then(|| {
                        active
                            .published_interrupt_rid
                            .map_or(InterruptionReport::New, InterruptionReport::Published)
                    }),
                )
            },
        );
        if state.fenced {
            dropped.extend(state.drop_queue());
            for id in state.preparing.clone() {
                state.settle_pending(
                    &id,
                    Err(error(
                        ErrorKind::WriteUncertain,
                        "Wake input commit could not be confirmed",
                    )),
                );
            }
        }
        state.asks.clear();
        state.clear_stream();
        state.touched = Instant::now();
        self.notify_list();
        (dropped, interrupted)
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

    pub(super) async fn close(&self, flush_usage: bool) -> Result<()> {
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
            self.close_dream().await;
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
        let close = if let Some(agent) = self.agent.lock().await.take() {
            agent.close().await
        } else {
            Ok(())
        };
        self.bus.subscribers.finish();
        let flush = if flush_usage {
            super::operations::flush(self).await
        } else {
            Ok(())
        };
        let sealed = self.log.seal().await;
        joined
            .and(close)
            .and(flush)
            .and(sealed)
            .and(self.gate.check_generation(self.stored.generation()))
    }
}

mod terminals;

#[cfg(test)]
mod tests;
