use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast};
use tokio_stream::wrappers::BroadcastStream;
use uuid::Uuid;

use crate::{
    boundary::{
        CancellationToken, Document, ErrorKind, GatewayError, Result, ResultStream,
        config::AgentOverrides,
        event::{
            Audience, Connection, ConnectionKey, ConnectionRegistry, Event, EventSink,
            EventSubscription,
        },
        message::{InboundMessage, RequestContext},
        session::{SessionPort, SessionStatus, SessionSubscription},
    },
    session::api::{
        CreateSession, SessionHttp, SessionIdentity, SessionListChange, SessionListFilter,
        SessionListRow, SessionListWatch, SessionStatusView, SessionUpdate,
    },
};

pub(super) const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

pub(super) fn doc(value: Value) -> Document {
    match value {
        Value::Object(object) => object,
        _ => panic!("expected object"),
    }
}

pub(super) fn error(kind: ErrorKind, detail: &str) -> GatewayError {
    GatewayError::new(kind, detail)
}

#[derive(Default)]
pub(super) struct Gate {
    pub(super) entered: Notify,
    pub(super) release: Notify,
    pub(super) request: Mutex<Option<CancellationToken>>,
}

impl Gate {
    async fn hold(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }
}

pub(super) struct Owner {
    pub(super) creates: Mutex<Vec<CreateSession>>,
    pub(super) resumes: Mutex<Vec<Option<AgentOverrides>>>,
    pub(super) posts: Mutex<Vec<InboundMessage>>,
    pub(super) updates: Mutex<Vec<(RequestContext, SessionUpdate)>>,
    pub(super) fork_calls: AtomicUsize,
    pub(super) rewind_calls: AtomicUsize,
    pub(super) aside_calls: AtomicUsize,
    pub(super) filters: Mutex<Vec<SessionListFilter>>,
    pub(super) limits: Mutex<Vec<usize>>,
    pub(super) interrupt: Mutex<Vec<String>>,
    pub(super) subscribe_inputs: Mutex<Vec<(SessionSubscription, CancellationToken)>>,
    pub(super) subscribe_gate: Mutex<Option<Arc<Gate>>>,
    pub(super) resolve_gate: Mutex<Option<Arc<Gate>>>,
    pub(super) get_gates: Mutex<VecDeque<Arc<Gate>>>,
    pub(super) get_calls: AtomicUsize,
    pub(super) aside_gates: Mutex<VecDeque<Arc<Gate>>>,
    pub(super) list_gates: Mutex<VecDeque<Arc<Gate>>>,
    pub(super) watch_gates: Mutex<VecDeque<Arc<Gate>>>,
    pub(super) held_post: Mutex<Option<CancellationToken>>,
    pub(super) post_entered: Notify,
    pub(super) io_failure: AtomicBool,
    pub(super) row_failure: AtomicBool,
    pub(super) rows: Mutex<HashMap<String, f64>>,
    pub(super) row_names: Mutex<HashMap<String, String>>,
    pub(super) list_changes: broadcast::Sender<Notice>,
    events: Mutex<HashMap<String, broadcast::Sender<Event>>>,
}

#[derive(Clone, Debug)]
pub(super) enum Notice {
    Sid(String),
    Archive,
    Reset,
}

impl Default for Owner {
    fn default() -> Self {
        Self {
            creates: Mutex::default(),
            resumes: Mutex::default(),
            posts: Mutex::default(),
            updates: Mutex::default(),
            fork_calls: AtomicUsize::new(0),
            rewind_calls: AtomicUsize::new(0),
            aside_calls: AtomicUsize::new(0),
            filters: Mutex::default(),
            limits: Mutex::default(),
            interrupt: Mutex::default(),
            subscribe_inputs: Mutex::default(),
            subscribe_gate: Mutex::default(),
            resolve_gate: Mutex::default(),
            get_gates: Mutex::default(),
            get_calls: AtomicUsize::new(0),
            aside_gates: Mutex::default(),
            list_gates: Mutex::default(),
            watch_gates: Mutex::default(),
            held_post: Mutex::default(),
            post_entered: Notify::new(),
            io_failure: AtomicBool::new(false),
            row_failure: AtomicBool::new(false),
            rows: Mutex::default(),
            row_names: Mutex::default(),
            list_changes: broadcast::channel(8).0,
            events: Mutex::default(),
        }
    }
}

fn known(sid: &str) -> Result<()> {
    if sid.starts_with("ghost") {
        return Err(error(
            ErrorKind::NotFound,
            "owner could not resolve session",
        ));
    }
    if sid == "archived" {
        return Err(error(ErrorKind::SessionArchived, "archived, restore first"));
    }
    Ok(())
}

fn identity(id: &str) -> SessionIdentity {
    SessionIdentity {
        session_id: id.to_owned(),
        template_name: Some("default".to_owned()),
        workspace: None,
        backend: "file".to_owned(),
        parent_session_id: None,
        title: None,
    }
}

pub(super) const LARGE_LIST_BYTES: usize = 17 * 1024 * 1024;

fn row(id: String, sort_time: f64) -> SessionListRow {
    let name = if id == "large-list" {
        "r".repeat(LARGE_LIST_BYTES)
    } else {
        "wire title".to_owned()
    };
    SessionListRow {
        id,
        sort_time,
        fields: doc(json!({"name": name, "status": "idle", "tags": [], "parent_session_id": null})),
    }
}

pub(super) const LARGE_HISTORY_BYTES: usize = 65 * 1024 * 1024;

fn large_snapshot(sid: &str, kind: &str) -> Event {
    let mut snapshot = event(sid, kind);
    let size = if sid == "oversized-replay" {
        128 * 1024 * 1024
    } else {
        LARGE_HISTORY_BYTES
    };
    snapshot.fields = doc(json!({"messages":[{
        "role":"user", "content":"x".repeat(size) + "界\n\"\\end"
    }]}));
    snapshot
}

fn event(sid: &str, kind: &str) -> Event {
    Event {
        kind: kind.to_owned(),
        session_id: Some(sid.to_owned()),
        request_id: String::new(),
        created_at: chrono::DateTime::UNIX_EPOCH.naive_utc(),
        uuid: None,
        fields: Document::new(),
    }
}

impl Owner {
    fn events_for(&self, sid: &str) -> broadcast::Sender<Event> {
        self.events
            .lock()
            .unwrap()
            .entry(sid.to_owned())
            .or_insert_with(|| broadcast::channel(4).0)
            .clone()
    }

    pub(super) fn emit(&self, sid: &str, kind: &str) {
        let _ = self.events_for(sid).send(event(sid, kind));
    }

    pub(super) fn emit_with_fields(&self, sid: &str, kind: &str, request: &str, fields: Value) {
        let mut event = event(sid, kind);
        event.request_id = request.to_owned();
        event.fields = doc(fields);
        self.events_for(sid).send(event).unwrap();
    }

    pub(super) fn emit_snapshot(&self, sid: &str, kind: &str) {
        self.events_for(sid)
            .send(large_snapshot(sid, kind))
            .unwrap();
    }
}

#[async_trait]
impl SessionPort for Owner {
    async fn post(&self, message: InboundMessage, cancel: &CancellationToken) -> Result<()> {
        let sid = &message.context.session_id;
        known(sid)?;
        match sid.as_str() {
            "hold" => {
                *self.held_post.lock().unwrap() = Some(cancel.clone());
                self.post_entered.notify_one();
                cancel.cancelled().await;
                return Err(error(ErrorKind::Cancelled, "uncertain admission cancelled"));
            }
            "write-failure" => {
                return Err(error(ErrorKind::WriteUncertain, "private storage path"));
            }
            "overloaded" => return Err(error(ErrorKind::Overloaded, "session inbox full")),
            "pinned" => return Err(error(ErrorKind::Conflict, "session pinned")),
            _ => {}
        }
        if message.tool_call_id.as_deref() == Some("stale") {
            return Err(error(ErrorKind::InvalidInput, "no active feedback waiter"));
        }
        self.posts.lock().unwrap().push(message);
        Ok(())
    }

    async fn interrupt(&self, sid: &str, _: &CancellationToken) -> Result<()> {
        known(sid)?;
        self.interrupt.lock().unwrap().push(sid.to_owned());
        Ok(())
    }

    async fn subscribe(
        &self,
        request: SessionSubscription,
        cancel: CancellationToken,
    ) -> Result<EventSubscription> {
        if request
            .kinds
            .as_ref()
            .is_some_and(|kinds| kinds.contains("unknown"))
        {
            return Err(error(ErrorKind::InvalidInput, "unknown event kind"));
        }
        let sid = request.session_id.clone();
        known(&sid)?;
        let sid = if sid == "alias" {
            "wire-review".to_owned()
        } else {
            sid
        };
        let mut prefix = vec![
            Ok(event(&sid, "session_init")),
            Ok(event(&sid, "context_stats")),
        ];
        if request.replay {
            let sync = if matches!(
                sid.as_str(),
                "large-replay" | "wire-replay" | "oversized-replay"
            ) {
                large_snapshot(&sid, "sync_session")
            } else {
                event(&sid, "sync_session")
            };
            prefix.insert(0, Ok(sync));
        }
        let receiver = self.events_for(&sid).subscribe();
        let kinds = request.kinds.clone();
        self.subscribe_inputs
            .lock()
            .unwrap()
            .push((request, cancel));
        let gate = self.subscribe_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.hold().await;
        }
        let live = BroadcastStream::new(receiver).filter_map(move |item| {
            let selected = match item {
                Ok(event)
                    if kinds
                        .as_ref()
                        .is_none_or(|kinds| kinds.contains(&event.kind)) =>
                {
                    Some(Ok(event))
                }
                Ok(_) => None,
                Err(_) => Some(Err(error(ErrorKind::Lagged, "slow subscriber"))),
            };
            std::future::ready(selected)
        });
        Ok(EventSubscription {
            session_id: sid,
            events: Box::pin(stream::iter(prefix).chain(live)),
        })
    }
}

#[async_trait]
impl SessionHttp for Owner {
    async fn create(
        &self,
        request: CreateSession,
        _: &CancellationToken,
    ) -> Result<SessionIdentity> {
        let mut result = identity(request.session_id.as_deref().unwrap_or("owner-generated"));
        result.workspace = request.workspace.clone();
        result.parent_session_id = request.parent_session_id.clone();
        result.title = request.title.clone();
        if result.session_id == "without-template" {
            result.template_name = None;
        }
        self.creates.lock().unwrap().push(request);
        Ok(result)
    }
    async fn resume(
        &self,
        sid: &str,
        agent: Option<AgentOverrides>,
        _: &CancellationToken,
    ) -> Result<SessionIdentity> {
        known(sid)?;
        self.resumes.lock().unwrap().push(agent);
        let mut result = identity(sid);
        if sid == "without-template" {
            result.template_name = None;
        }
        Ok(result)
    }
    async fn fork(
        &self,
        sid: &str,
        target: &str,
        _: &CancellationToken,
    ) -> Result<(String, Option<String>)> {
        self.fork_calls.fetch_add(1, Ordering::SeqCst);
        known(sid)?;
        Ok(("forked".to_owned(), (target == "current").then(String::new)))
    }
    async fn canonical_session_id(
        &self,
        sid: &str,
        _: &CancellationToken,
    ) -> Result<Option<String>> {
        let gate = self.resolve_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.hold().await;
        }
        if self.io_failure.load(Ordering::SeqCst) {
            return Err(error(ErrorKind::Unavailable, "lookup I/O unavailable"));
        }
        if sid == "alias" {
            return Ok(Some("wire-review".to_owned()));
        }
        Ok(known(sid).is_ok().then(|| sid.to_owned()))
    }
    async fn get(
        &self,
        sid: &str,
        cancel: &CancellationToken,
    ) -> Result<crate::boundary::storage::HistoryRecord> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        let gate = self.get_gates.lock().unwrap().pop_front();
        if let Some(gate) = gate {
            *gate.request.lock().unwrap() = Some(cancel.clone());
            gate.hold().await;
        }
        known(sid)?;
        let messages = match sid {
            "large-history" => Value::Array(vec![
                json!({"role":"user", "content":"x".repeat(LARGE_HISTORY_BYTES)}),
            ]),
            "slow-reader" => Value::Array(vec![
                json!({"role":"user", "content":"s".repeat(8 * 1024 * 1024)}),
            ]),
            _ => json!([]),
        };
        Ok(doc(
            json!({"session_id": sid, "name": null, "template_name": "default", "workspace": null, "status": "idle", "messages": messages, "agent": null}),
        ).into())
    }
    async fn info(&self, sid: &str, _: &CancellationToken) -> Result<Document> {
        known(sid)?;
        Ok(doc(
            json!({"session_id": sid, "status": "idle", "session_name": null}),
        ))
    }
    async fn status(&self, sid: &str, _: &CancellationToken) -> Result<SessionStatusView> {
        known(sid)?;
        let status = match sid {
            "cold" => SessionStatus::Inactive,
            "working" => SessionStatus::Working,
            "waiting" => SessionStatus::Waiting,
            _ => SessionStatus::Idle,
        };
        Ok(SessionStatusView {
            session_id: sid.to_owned(),
            status,
            last_turn_end: None,
            last_turn_subtype: None,
        })
    }
    async fn branches(&self, sid: &str, _: &CancellationToken) -> Result<Document> {
        known(sid)?;
        Ok(doc(json!({"targets": []})))
    }
    async fn cache(&self, sid: &str, limit: usize, _: &CancellationToken) -> Result<Document> {
        self.limits.lock().unwrap().push(limit);
        Ok(doc(
            json!({"session_id": sid, "summary": {}, "forks": [], "calls": []}),
        ))
    }
    async fn list(
        &self,
        filter: SessionListFilter,
        _: &CancellationToken,
    ) -> Result<Vec<SessionListRow>> {
        if self.io_failure.load(Ordering::SeqCst) {
            return Err(error(ErrorKind::Unavailable, "disk I/O unavailable"));
        }
        self.filters.lock().unwrap().push(filter);
        let gate = self.list_gates.lock().unwrap().pop_front();
        if let Some(gate) = gate {
            gate.hold().await;
        }
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .map(|(sid, time)| row(sid.clone(), *time))
            .collect())
    }
    async fn watch_list(&self, _: CancellationToken) -> Result<SessionListWatch> {
        let receiver = self.list_changes.subscribe();
        let rows = self
            .list(SessionListFilter::default(), &CancellationToken::new())
            .await?;
        let changes = BroadcastStream::new(receiver).map(|item| match item {
            Ok(Notice::Sid(sid)) => Ok(SessionListChange::Changed(sid)),
            Ok(Notice::Archive) => Ok(SessionListChange::ArchiveChanged),
            Ok(Notice::Reset) => Ok(SessionListChange::Reset),
            Err(_) => Err(error(ErrorKind::Lagged, "list changes lagged")),
        });
        let gate = self.watch_gates.lock().unwrap().pop_front();
        if let Some(gate) = gate {
            gate.hold().await;
        }
        Ok(SessionListWatch {
            rows,
            changes: Box::pin(changes),
        })
    }
    async fn list_row(&self, id: &str, _: &CancellationToken) -> Result<Option<SessionListRow>> {
        if self.row_failure.load(Ordering::SeqCst) {
            return Err(error(ErrorKind::Unavailable, "row disk I/O failed"));
        }
        Ok(self.rows.lock().unwrap().get(id).map(|time| {
            let mut row = row(id.to_owned(), *time);
            if let Some(name) = self.row_names.lock().unwrap().get(id) {
                row.fields.insert("name".to_owned(), json!(name));
            }
            row
        }))
    }
    async fn list_archived(&self, _: &CancellationToken) -> Result<Vec<Document>> {
        Ok(Vec::new())
    }
    async fn update(
        &self,
        context: RequestContext,
        update: SessionUpdate,
        _: &CancellationToken,
    ) -> Result<()> {
        known(&context.session_id)?;
        self.updates.lock().unwrap().push((context, update));
        Ok(())
    }
    async fn tag(
        &self,
        sid: &str,
        add: Vec<String>,
        remove: Vec<String>,
        _: &CancellationToken,
    ) -> Result<Document> {
        known(sid)?;
        Ok(doc(
            json!({"session_id": sid, "tags": add, "added": add, "removed": remove, "tag_meta": {}}),
        ))
    }
    async fn release(&self, sid: &str, _: &CancellationToken) -> Result<(bool, String)> {
        known(sid)?;
        Ok((false, "not loaded".to_owned()))
    }
    async fn rewind(
        &self,
        context: RequestContext,
        target: &str,
        _: &CancellationToken,
    ) -> Result<Option<String>> {
        self.rewind_calls.fetch_add(1, Ordering::SeqCst);
        known(&context.session_id)?;
        Ok((target != "current").then(|| "rewound".to_owned()))
    }
    async fn set_archived(
        &self,
        sid: &str,
        archived: bool,
        _: &CancellationToken,
    ) -> Result<Document> {
        known(sid)?;
        if sid == "write-failure" {
            return Err(error(ErrorKind::WriteUncertain, "rollback uncertain"));
        }
        Ok(doc(
            json!({"session_id": sid, "archived": archived, "changed": true, "detail": if archived { "archived" } else { "restored" }}),
        ))
    }
    async fn compact(
        &self,
        context: RequestContext,
        _: Option<String>,
        _: &CancellationToken,
    ) -> Result<Document> {
        match context.session_id.as_str() {
            "timeout" => Err(error(ErrorKind::TimedOut, "deadline")),
            "cancelled" => Err(error(ErrorKind::Cancelled, "interrupted")),
            "provider-error" => Err(error(ErrorKind::Internal, "private upstream details")),
            "hold" => std::future::pending().await,
            sid => {
                known(sid)?;
                Ok(doc(json!({"original_tokens":100,"compressed_tokens":25})))
            }
        }
    }
    async fn aside(
        &self,
        context: RequestContext,
        content: String,
        _: CancellationToken,
    ) -> Result<Document> {
        self.aside_calls.fetch_add(1, Ordering::SeqCst);
        let gate = self.aside_gates.lock().unwrap().pop_front();
        if let Some(gate) = gate {
            gate.hold().await;
        }
        known(&context.session_id)?;
        if context.session_id == "cancelled" {
            return Err(error(ErrorKind::Cancelled, "interrupted"));
        }
        Ok(doc(
            json!({"request_id": context.request_id, "content": content, "stop_reason": null, "tools_ignored": [], "usage": {"prompt_tokens": 0, "completion_tokens": 0, "cached_tokens": 0}, "cache_expected_tokens": null, "cache_verdict": "", "duration_ms": 0}),
        ))
    }
}

struct Link {
    key: ConnectionKey,
    closed: CancellationToken,
    sessions: HashMap<String, ResultStream<Event>>,
    list: Option<ResultStream<Document>>,
    generation: u64,
}

#[derive(Default)]
pub(super) struct Registry {
    links: Mutex<HashMap<String, Link>>,
    pub(super) reject_session_bind: AtomicBool,
}

impl Registry {
    pub(super) fn connect(&self, id: &str) {
        let link = Link {
            key: ConnectionKey {
                client_id: id.to_owned(),
                instance: Uuid::new_v4(),
            },
            closed: CancellationToken::new(),
            sessions: HashMap::new(),
            list: None,
            generation: 0,
        };
        if let Some(previous) = self.links.lock().unwrap().insert(id.to_owned(), link) {
            previous.closed.cancel();
        }
    }

    pub(super) fn take_session(&self, client: &str, sid: &str) -> Option<ResultStream<Event>> {
        self.links
            .lock()
            .unwrap()
            .get_mut(client)?
            .sessions
            .remove(sid)
    }

    pub(super) fn has_session(&self, client: &str, sid: &str) -> bool {
        self.links
            .lock()
            .unwrap()
            .get(client)
            .is_some_and(|link| link.sessions.contains_key(sid))
    }

    pub(super) fn take_list(&self, client: &str) -> Option<ResultStream<Document>> {
        self.links.lock().unwrap().get_mut(client)?.list.take()
    }

    pub(super) fn has_list(&self, client: &str) -> bool {
        self.links
            .lock()
            .unwrap()
            .get(client)
            .is_some_and(|link| link.list.is_some())
    }
}

impl EventSink for Registry {
    fn publish(&self, _: Audience, _: Event) -> Result<()> {
        panic!("HTTP does not publish through EventSink")
    }
}

impl ConnectionRegistry for Registry {
    fn lookup(&self, client_id: &str) -> Result<Connection> {
        let links = self.links.lock().unwrap();
        let link = links
            .get(client_id)
            .ok_or_else(|| error(ErrorKind::NotFound, "client not connected"))?;
        Ok(Connection {
            key: link.key.clone(),
            closed: link.closed.clone(),
        })
    }
    fn authorize_list(&self, id: &str, token: &str) -> Result<Connection> {
        let connection = self.lookup(id)?;
        if id == "tool" {
            return Err(error(
                ErrorKind::NotFound,
                "client is not connected for session list events",
            ));
        }
        if token != TOKEN {
            return Err(error(
                ErrorKind::Forbidden,
                "invalid session list subscription token",
            ));
        }
        Ok(connection)
    }
    fn bind_session(&self, key: &ConnectionKey, subscription: EventSubscription) -> Result<()> {
        let mut links = self.links.lock().unwrap();
        let link = links
            .get_mut(&key.client_id)
            .filter(|link| &link.key == key && !link.closed.is_cancelled());
        if let Some(link) = link.filter(|_| !self.reject_session_bind.load(Ordering::SeqCst)) {
            link.sessions
                .insert(subscription.session_id, subscription.events);
            return Ok(());
        }
        Err(error(ErrorKind::NotFound, "client not connected"))
    }
    fn bind_session_with_initial(
        &self,
        key: &ConnectionKey,
        mut subscription: EventSubscription,
        initial: Vec<Event>,
    ) -> Result<()> {
        use futures_util::StreamExt;
        subscription.events = Box::pin(
            futures_util::stream::iter(initial.into_iter().map(Ok)).chain(subscription.events),
        );
        self.bind_session(key, subscription)
    }
    fn unbind_session(&self, key: &ConnectionKey, sid: &str) {
        if let Some(link) = self
            .links
            .lock()
            .unwrap()
            .get_mut(&key.client_id)
            .filter(|link| &link.key == key)
        {
            link.sessions.remove(sid);
        }
    }
    fn bind_list(
        &self,
        key: &ConnectionKey,
        generation: u64,
        frames: ResultStream<Document>,
    ) -> Result<()> {
        let mut links = self.links.lock().unwrap();
        let link = links
            .get_mut(&key.client_id)
            .filter(|link| &link.key == key)
            .ok_or_else(|| error(ErrorKind::NotFound, "lost connection"))?;
        if link.generation >= generation {
            return Err(error(
                ErrorKind::Conflict,
                "session list generation is obsolete",
            ));
        }
        link.generation = generation;
        link.list = Some(frames);
        Ok(())
    }
    fn unbind_list_through(&self, key: &ConnectionKey, generation: u64) -> Result<()> {
        let mut links = self.links.lock().unwrap();
        let link = links
            .get_mut(&key.client_id)
            .filter(|link| &link.key == key)
            .ok_or_else(|| error(ErrorKind::NotFound, "lost connection"))?;
        if generation >= link.generation {
            link.generation = generation;
            link.list = None;
        }
        Ok(())
    }
    fn unbind_list(&self, key: &ConnectionKey, generation: u64) {
        if let Some(link) = self
            .links
            .lock()
            .unwrap()
            .get_mut(&key.client_id)
            .filter(|link| &link.key == key && link.generation == generation)
        {
            link.list = None;
        }
    }
}
